//! Pipelines for queries with groups.
//!
//! A plan can group the groups of another grouping again, which takes one stage for each of them. Aggregates of distinct values
//! take one more:
//!
//! ```text
//! SELECT k, count(DISTINCT x), count(DISTINCT y), sum(z) FROM t GROUP BY k
//!
//!        ┌─→ by k and x, with sum(z) ─┐
//! table ─┤                            ├─→ by k: values of x, values of y, sum(z) ─→ result
//!        └─→ by k and y ──────────────┘
//! ```
//!
//! So in the first stage, each group is a part of a group of the query, with one value. In the second one, these parts are
//! merged, and each of them is a single row for the aggregates of that value.
//!
//! A list with the different values of a group, in any order, works in the same way: these are the rows that it's made from.
//!
//! `mode(x)` is similar: its first stage also counts the rows with each value. Then it's about the best one of these rows, see [`best`](super::best).
//!
//! Medians and other quantiles need the values at some places of each group. For these, all rows are sorted by the keys and the value, next to the groupings of the
//! first stage. What's left after that is a single row for each group, with the values at all of these places. For the second stage, it's also a part of the
//! group. See [`SortedGroups`].
//!
//! `string_agg` needs that as well if it says how to sort the texts, only that the ones of all rows of a group are put together after sorting, so that a single row
//! is left. In the order of the table, there's no need for that in simple cases, see [`pieces`](crate::pieces). If each text only counts once, the rows are grouped by the keys and the text first, and then these groups are sorted by where they came first:
//!
//! ```text
//! SELECT k, string_agg(DISTINCT x, ','), sum(z) FROM t GROUP BY k
//!
//!        ┌─→ by k and x, with the first place ─→ sorted by k and place ─→ put together ─┐
//! table ─┤                                                                              ├─→ by k: text, sum(z) ─→ result
//!        └─→ by k, with sum(z) ─────────────────────────────────────────────────────────┘
//! ```
//!
//! With several sets of keys, as in `ROLLUP`, there's all of that for each of them. But only the largest one gets the rows of the table, and the
//! parts of all others are merged from those of a larger one, see [`sets`]. In the end, the groups of all of them are rows of the same result, or
//! go into the same grouping after that.

mod by_code;

use super::{
    Ending, Query, RunningKey, Table,
    first::FirstKeys,
    numbers,
    output::{self, Complete, Groups},
    sets::{self, View},
    states::{Extreme, Kept, Key, LARGEST_KNOWN, NULLS_IN_TAG, Numbered, State, Stored, size_for, states},
    steps::Steps,
};
use crate::{Aggregate, Arithmetic, BestRow, Bounds, Column, ColumnType, ConstantText, Error, Expr, ExprKind, Facts, FieldType, FloatFunction, Grouped, Grouping, Input, KeySet, Loop, Merge, Next, OfCounts, Output, OutputColumn, OverTable, Pipeline, Rank, Result, RowFunction, RowsToSort, RunningGroups, SortKey, SortedGroups, Step, TextFunction, TextOfRows, Type, Value, Ways, lists::ListRow, plan::{collected, with_sorted_texts}, GroupHashing, Hashing};
use std::{iter::repeat_n, ops::Range};

/// Takes the groupings of the plan, starting with the one that reads the table.
/// If the rows are groups already, `early` says what they have. `can_have_codes` is whether they really come from a table.
pub fn build(queries: Vec<Query>, ending: &Ending, table: &mut Table, hashing: Hashing, running: Option<RunningKey>, early: Option<&EarlyStates>, can_have_codes: bool) -> Result<Grouped> {
    let first = if let ([query], None) = (&queries[..], &running) { FirstKeys::new(query, ending, table).map(|first| (query.clone(), first)) } else { None };
    let mut levels: Vec<Level> = vec![];
    let mut facts = table.facts();
    let mut sorted = vec![];
    // The levels that get the rows of the table, and those whose groups are the rows of the next query.
    let (mut from_table, mut ends): (Vec<usize>, Vec<usize>) = (vec![], vec![]);
    for query in queries {
        let is_first = levels.is_empty();
        let added = Level::add(query, &facts, hashing, &mut levels)?;
        if !added.values.is_empty() && !is_first {
            return Err(Error::Unsupported("sorted values of groups, in the same query".into()));
        }
        for SortedValue { value, kind, from, parts, to } in added.values {
            let level = &levels[to];
            let then = |left: &mut Table| level.over_table(left, Some(&parts));
            sorted.push((to, match (kind, from) {
                (Sorted::Ranks { ranks, is_distinct }, _) => output::ranks(&level.query.keys, &value, &ranks, is_distinct, &facts, table, then),
                (Sorted::Text(of), None) => output::concat(&level.query.keys, &of, &facts, table, then),
                (Sorted::Text(of), Some(from)) => output::concat_of_groups(from, levels[from].complete(), &of, order_of_groups(&of, &levels[from].query), then),
            }));
        }
        for end in ends {
            levels[end].next.extend(added.first.iter().map(|to| Edge { to: *to, parts: None }));
        }
        if is_first {
            from_table = added.first;
        }
        (facts, ends) = (added.facts, added.ends);
    }

    // Only the groups of the table's rows are numbered, and not what's grouped again after that.
    if let Some(RunningKey { key, .. }) = running.filter(|_| hashing.mask == u32::MAX) {
        from_table.iter().for_each(|number| levels[*number].number_groups(key));
    }

    // Each one has to wait for all that it gets something from. These have smaller numbers.
    let mut stages = vec![0; levels.len()];
    let groups_to_sort = |(to, sorted): &(usize, SortedGroups)| if let RowsToSort::OfGroups { from, .. } = sorted.rows { Some((from, *to)) } else { None };
    let through_sorting: Vec<(usize, usize)> = sorted.iter().filter_map(groups_to_sort).collect();
    sorted.iter().for_each(|(to, _)| stages[*to] = 1);
    for (number, level) in levels.iter().enumerate() {
        let next = level.next.iter().map(|edge| edge.to).chain(through_sorting.iter().filter(|(from, _)| *from == number).map(|(_, to)| *to));
        next.for_each(|to| stages[to] = stages[to].max(stages[number] + 1));
    }
    let mut order: Vec<usize> = (0..levels.len()).collect();
    order.sort_by_key(|number| stages[*number]);
    let place = |number: usize| order.iter().position(|other| *other == number).expect("all of them are there");

    let scan: Vec<Ways<OverTable>> = from_table.iter().map(|number| levels[*number].over(table, None, early)).collect();
    let can_have_codes = can_have_codes && sorted.is_empty() && first.is_none() && early.is_none() && running.is_none();
    let by_code = if let ([number], true) = (&from_table[..], can_have_codes) { by_code::by_code(&levels[*number], table) } else { None };
    // Not if there's something to count or to filter, or if a row could fail that isn't looked at then.
    let row_can_fail = scan.iter().any(|ways| ways.aggregate.all.can_fail()) || table.can_fail() || table.filter_can_fail();
    let any_is_right = levels.len() == 1 && ends.len() == 1 && levels[0].stored.states.is_empty() && levels[0].query.having.is_none() && ending.sort.is_empty();
    // Then the first ones that are there are enough.
    let first = first.filter(|_| !row_can_fail && !any_is_right && !from_table.is_empty());
    let first_groups = first.as_ref().map(|(query, first)| {
        first.filter(table);
        let known = table.facts();
        first.finish(query, &levels[from_table[0]], &|number| known.of(number))
    });
    // Without an order, others could be in the result that don't have all of their rows.
    let ending = &Ending { sort: first.as_ref().filter(|_| ending.sort.is_empty()).map_or(ending.sort, |(_, first)| &first.sort), ..*ending };
    let first = first.as_ref().map(|(_, first)| first);
    let results = ends.iter().map(|end| output::of_groups(Complete { first, ..levels[*end].complete() }, ending));
    let (mut rows, others): (Vec<Pipeline>, Vec<_>) = results.map(|(rows, table, output)| (rows, (table, output))).unzip();
    let can_fail = others.iter().any(|(_, output)| output.can_fail);
    // They are the same for all of them, apart from that.
    let (group_table, output) = others.into_iter().next().expect("there is at least one grouping");
    let output = Output { can_fail, ..output };
    let can_fail = output.can_fail || scan.iter().any(|ways| ways.aggregate.all.can_fail()) || table.can_fail();
    let enough = ending.limit.filter(|_| any_is_right && !can_fail).map(|limit| limit.saturating_add(ending.offset));
    let groupings = order.iter().map(|&number| Grouping {
        stage: stages[number],
        rows: ends.iter().zip(&mut rows).filter(|(end, _)| **end == number).map(|(_, rows)| std::mem::take(rows)).collect(),
        // The ones after it need complete groups if these are rows for them, or if each value counts once.
        passes_on: !ends.contains(&number)
            && levels[number].next.iter().all(|edge| edge.parts.as_ref().is_some_and(|parts| parts.values.is_empty()))
            && through_sorting.iter().all(|(from, _)| *from != number),
        // Groups of these groups are like any others.
        ..levels[number].grouping(&levels, &place, running.filter(|_| from_table.contains(&number)))
    });
    let groupings = groupings.collect();
    let sorted = sorted.into_iter().map(|(to, sorted)| {
        let rows = if let RowsToSort::OfGroups { from, rows } = sorted.rows { RowsToSort::OfGroups { from: place(from), rows } } else { sorted.rows };
        SortedGroups { to: place(to), rows, ..sorted }
    }).collect();
    // Groups are only complete at the end of a dictionary then, which can be much later than once there are enough of them.
    let by_code = by_code.filter(|_| enough.is_none());
    Ok(Grouped { scan, sorted, groupings, enough, first: first_groups, by_code, table: group_table, output })
}

/// What the rows of a table have for the states of a grouping if they are groups themselves, see [`early`].
pub struct EarlyStates {
    states: Vec<(State, EarlyState)>,
}

enum EarlyState {
    /// All of its numbers.
    Numbers(Vec<Expr>),
    /// The smallest or largest value. It can't be merged as it is, because other bounds may be known about the rows of the grouping.
    Value(Expr),
}

impl EarlyStates {
    fn origin(&self, state: &State) -> Origin {
        match self.states.iter().find(|(other, _)| other == state) {
            Some((_, EarlyState::Numbers(columns))) => Origin::Columns(columns.clone()),
            Some((_, EarlyState::Value(value))) => Origin::Value(value.clone()),
            None => unreachable!("the groups have all states"),
        }
    }
}

/// What groups need to have so that their rows don't have to be looked at again: everything that the groupings keep that get the rows of a table.
/// `None` if that's not possible.
pub fn needed_states(queries: &[Query], facts: &Facts) -> Option<Vec<State>> {
    let mut levels = vec![];
    let added = Level::add(queries.first()?.clone(), facts, Hashing::default(), &mut levels).ok()?;
    let mut states: Vec<State> = vec![];
    for state in added.first.iter().flat_map(|number| levels[*number].stored.states.iter()).map(|kept| kept.state.clone()) {
        // The addresses of texts are only right for as long as the batch is there.
        if matches!(state, State::ExtremeText { .. } | State::Texts { .. } | State::Best(_)) {
            return None;
        }
        if !states.contains(&state) {
            states.push(state);
        }
    }
    added.values.is_empty().then_some(states)
}

/// Groups that are made of the rows of a table before anything else happens with them. They are rows of another table then.
pub struct EarlyGroups {
    pub ways: Ways<OverTable>,
    pub grouping: Grouping,
    /// Makes the rows from the groups.
    pub rows: Pipeline,
    /// Where its columns are in these.
    pub columns: Vec<(usize, OutputColumn)>,
    pub width: usize,
}

/// The columns that such a table has for some states, starting with this number. `own` makes something about the rows of the table that's grouped from the
/// expressions of the states. The facts are about these rows.
pub fn early_states(states: &[State], first: usize, own: &dyn Fn(&Expr) -> Expr, facts: &Facts) -> (EarlyStates, Vec<Column>) {
    let mut columns = vec![];
    let mut add = |ty: Type, nullable: bool| {
        columns.push(Column::any(ty, nullable));
        Expr::column(first + columns.len() - 1, ty)
    };
    let state = |state: &State| {
        let early = match state {
            State::Extreme { value, .. } => EarlyState::Value(add(value.ty, own(value).bounds_in(facts).nullable)),
            state => EarlyState::Numbers(state.fields(facts).into_iter().map(|(ty, _)| add(number_type(ty), false)).collect()),
        };
        (state.clone(), early)
    };
    let states = states.iter().map(state).collect();
    (EarlyStates { states }, columns)
}

/// What a field is as a column. Only its bits matter.
fn number_type(ty: FieldType) -> Type {
    if ty.width() == 4 { Type::Int32 } else { Type::Int64 }
}

/// Makes these groups. The table is the one with the rows, `columns` are its columns that something else needs, and the columns with states get the numbers
/// from `first` on.
pub fn early(table: &mut Table, facts: &Facts, columns: &[usize], states: &[State], own: &dyn Fn(&Expr) -> Expr, first: usize, hashing: Hashing) -> Result<EarlyGroups> {
    let keys: Vec<Expr> = columns.iter().map(|number| Expr::column(*number, facts.columns[*number].ty)).collect();
    let extreme = |state: &State| match state {
        State::Extreme { value, largest } => Some(if *largest { Aggregate::Max(own(value)) } else { Aggregate::Min(own(value)) }),
        _ => None,
    };
    let query = Query { keys, sets: vec![], aggregates: states.iter().filter_map(extreme).collect(), having: None };
    let mut kept = self::states(&query, facts);
    let others: Vec<Option<State>> = states.iter().map(|state| extreme(state).is_none().then(|| state.map(own))).collect();
    for state in others.iter().flatten() {
        if !kept.contains(state) {
            kept.push(state.clone());
        }
    }
    let stored = Stored::grouped(&query.keys, kept, facts, &[State::Rows])?;
    let level = Level { query, facts: facts.clone(), stored, hashing: hashing.of_grouping(0), view: None, is_part: true, is_only_about_values: false, next: vec![] };
    let ways = level.over_table(table, None);

    let mut steps = Steps::default();
    let mut groups = Groups::new(&mut steps, level.complete());
    let (mut cells, mut places) = (vec![], vec![]);
    for (position, number) in columns.iter().enumerate() {
        let values = groups.column(&mut steps, position);
        places.push((*number, output::add_cells(&mut steps, &mut cells, facts.columns[*number].ty, &values[..1])));
    }
    let (mut next, mut extremes) = (first, columns.len()..);
    for (state, other) in states.iter().zip(&others) {
        match other {
            None => {
                let values = groups.column(&mut steps, extremes.next().expect("there's no end"));
                let ty = state.exprs()[0].ty;
                places.push((next, output::add_cells(&mut steps, &mut cells, ty, &values[..1])));
                next += 1;
            }
            Some(state) => for field in level.stored.fields(state).expect("it's kept") {
                let value = steps.add(|out| Step::Field { out, field });
                places.push((next, output::add_cells(&mut steps, &mut cells, number_type(level.stored.layout.fields[field].ty), &[value])));
                next += 1;
            },
        }
    }
    let width = cells.len();
    steps.push(Step::Output { cells });
    let rows = Pipeline { layout: level.stored.layout.clone(), loops: vec![steps.build(Input::Slots)], ..Pipeline::default() };
    let grouping = Grouping { passes_on: true, ..level.grouping(&[], &|number| number, None) };
    Ok(EarlyGroups { ways, grouping, rows, columns: places, width })
}

/// A grouping, before its pipelines are made.
pub struct Level {
    query: Query,
    /// About its input.
    facts: Facts,
    stored: Stored,
    /// No other one has the same.
    hashing: GroupHashing,
    /// If the query has several sets of keys, and this is the grouping for one of them.
    view: Option<View>,
    /// Whether its groups are only parts of those of the query.
    is_part: bool,
    /// Whether others pass everything on that isn't about the values here. It can still have a count of its own, for how often each value comes.
    is_only_about_values: bool,
    /// Where they go once they are complete, apart from the result.
    next: Vec<Edge>,
}

/// The way of groups from one level to another one.
struct Edge {
    to: usize,
    /// If they are only parts of the groups there. Otherwise, they are rows, and the columns there are the keys and aggregates of this level.
    parts: Option<Parts>,
}

/// Rows or groups that are parts of the groups in the next stage.
struct Parts {
    /// What its keys, or columns, are called there.
    names: Vec<Expr>,
    /// The columns there that are about its value, which nothing else has. They are the last names, and there are none if it has no value of its own.
    values: Range<usize>,
}

/// A value that has to be sorted. Then little is left of each group.
struct SortedValue {
    value: Expr,
    kind: Sorted,
    /// The level whose groups are sorted, if these aren't the rows of the table.
    from: Option<usize>,
    /// What's left as parts of groups, and the level that they go to.
    parts: Parts,
    to: usize,
}

/// A value, and what has to happen to it before something can be aggregated.
#[derive(Clone, PartialEq)]
struct Prepared {
    value: Expr,
    before: Before,
}

#[derive(Clone, PartialEq)]
enum Before {
    /// Each of them comes only once. If it's counted, how often it did before is another column. The last ones are something that's calculated from it, because that's only
    /// possible for the rows of a table: the pieces of a [large decimal](crate::large).
    Distinct { is_counted: bool, others: Vec<Expr> },
    Sorted(Sorted),
}

/// What's left of sorted values.
#[derive(Clone, PartialEq)]
enum Sorted {
    /// The ones with these ranks. Each of them is a column.
    Ranks { ranks: Vec<Rank>, is_distinct: bool },
    /// A single text with all of them.
    Text(TextOfRows),
}

impl Prepared {
    /// If each text only counts once, a grouping finds these first.
    fn different_texts(&self) -> Option<&TextOfRows> {
        if let Before::Sorted(Sorted::Text(of)) = &self.before { Some(of).filter(|of| of.is_distinct) } else { None }
    }

    fn is_distinct(&self) -> bool {
        matches!(self.before, Before::Distinct { .. })
    }

    /// The types and bounds of its columns. The facts are about the rows that they are made from.
    fn columns(&self, facts: &Facts) -> Vec<Column> {
        let value = Column { ty: self.value.ty, bounds: self.value.clone().ordered().bounds_in(facts) };
        match &self.before {
            Before::Sorted(Sorted::Ranks { ranks, .. }) => {
                let distance = Column { ty: Type::Float64, bounds: Bounds::new(0, 1f64.to_bits() as i64) };
                ranks.iter().map(|rank| if rank.is_value() { value } else { distance }).collect()
            }
            Before::Distinct { is_counted, others } => {
                let count = is_counted.then(|| Column { ty: Type::Int64, bounds: facts.count_bounds() });
                [value].into_iter().chain(count).chain(others.iter().map(|other| Column { ty: other.ty, bounds: other.bounds_in(facts) })).collect()
            }
            _ => vec![value],
        }
    }

    /// Where the columns of another one are among these. `None` if it's about something else.
    fn find(&self, other: &Prepared) -> Option<Vec<usize>> {
        if self.value != other.value {
            return None;
        }
        match (&self.before, &other.before) {
            (Before::Distinct { is_counted, others: own }, Before::Distinct { is_counted: other, others }) => {
                let place = |other: &Expr| own.iter().position(|own| own == other).map(|number| 1 + *is_counted as usize + number);
                (0..1 + *other as usize).map(|number| (number == 0 || *is_counted).then_some(number)).chain(others.iter().map(place)).collect()
            }
            (Before::Sorted(Sorted::Ranks { ranks, is_distinct }), Before::Sorted(Sorted::Ranks { ranks: others, is_distinct: other })) if is_distinct == other => {
                others.iter().map(|other| ranks.iter().position(|rank| rank == other)).collect()
            }
            (own, other) => (own == other).then(|| vec![0]),
        }
    }

    /// Takes over what another one needs, if it's about the same.
    fn add(&mut self, other: &Prepared) -> bool {
        if self.value != other.value {
            return false;
        }
        match (&mut self.before, &other.before) {
            (Before::Distinct { is_counted, others: own }, Before::Distinct { is_counted: other, others }) => {
                *is_counted |= other;
                let new: Vec<Expr> = others.iter().filter(|other| !own.contains(other)).cloned().collect();
                own.extend(new);
            }
            (Before::Sorted(Sorted::Ranks { ranks, is_distinct }), Before::Sorted(Sorted::Ranks { ranks: others, is_distinct: other })) if is_distinct == other => {
                for rank in others {
                    if !ranks.contains(rank) {
                        ranks.push(*rank);
                    }
                }
            }
            (own, other) => return own == other,
        }
        true
    }
}

/// All values that something has to happen to first. Their columns come after those of the input.
struct Values {
    all: Vec<Prepared>,
    /// The first column of each of them, and where they end.
    first: Vec<usize>,
}

impl Values {
    fn new(aggregates: &[Aggregate], facts: &Facts) -> Values {
        let mut all: Vec<Prepared> = vec![];
        for value in aggregates.iter().filter_map(Aggregate::value_before) {
            if !all.iter_mut().any(|other| other.add(&value)) {
                all.push(value);
            }
        }
        let mut first = vec![facts.columns.len()];
        for value in &mut all {
            if let Before::Sorted(Sorted::Ranks { ranks, .. }) = &mut value.before && let Rank::Between(fraction) = ranks[0] {
                // The first one has to be about a value, also if that isn't needed.
                ranks.insert(0, Rank::Below(fraction));
            }
            first.push(first.last().expect("there's always one") + value.columns(facts).len());
        }
        Values { all, first }
    }

    /// The numbers of the columns of one of them.
    fn columns(&self, number: usize) -> Range<usize> {
        self.first[number]..self.first[number + 1]
    }

    /// Those that an aggregate needs.
    fn columns_of(&self, value: &Prepared) -> Vec<usize> {
        let found = self.all.iter().enumerate().find_map(|(number, other)| Some((number, other.find(value)?)));
        let (number, columns) = found.expect("it's one of the values");
        columns.into_iter().map(|column| self.first[number] + column).collect()
    }
}

/// What's needed for the order of texts that only count once: these are the aggregates of a grouping by the keys and the text.
fn aggregates_for_order(of: &TextOfRows) -> Vec<Aggregate> {
    let others = of.order.iter().map(|key| &key.expr).filter(|expr| **expr != of.text);
    // All of them are the same. If they don't decide, it's the place where the text comes first.
    let mut aggregates: Vec<Aggregate> = others.chain([&Expr::place()]).cloned().map(Aggregate::Min).collect();
    if of.order.iter().any(|key| key.expr == of.text) {
        aggregates.pop();
    }
    aggregates
}

/// The same order in terms of the columns of these groups.
fn order_of_groups(of: &TextOfRows, query: &Query) -> Vec<SortKey> {
    let aggregate = |number: usize| Expr::column(query.keys.len() + number, query.aggregates[number].ty());
    let text = Expr::column(query.keys.len() - 1, Type::Text);
    let mut others = (0..query.aggregates.len()).map(aggregate);
    let mut order: Vec<SortKey> = of.order.iter().map(|key| SortKey { expr: if key.expr == of.text { text.clone() } else { others.next().expect("it's one of them") }, ..*key }).collect();
    order.extend(others.map(|expr| SortKey { expr, descending: false, nulls_first: false }));
    order
}

/// What's known about the levels of a query, once these are there.
struct Added {
    /// Those that get its rows.
    first: Vec<usize>,
    /// What the last ones need in addition to that.
    values: Vec<SortedValue>,
    /// Those whose groups are the ones of the query. If the same set of keys is there twice, so is its level.
    ends: Vec<usize>,
    /// About its groups.
    facts: Facts,
}

impl Level {
    /// Adds the grouping of a query, or one for each of its sets of keys, and what comes before that: groupings for its distinct values. The
    /// values for its medians are up to the caller. The facts are about its rows.
    fn add(query: Query, facts: &Facts, hashing: Hashing, levels: &mut Vec<Level>) -> Result<Added> {
        // Groups can count exactly.
        let exact: Vec<Aggregate> = query.aggregates.into_iter().map(Aggregate::exact).collect();
        let query = Query { aggregates: with_sorted_texts(&exact, &query.sets), ..query };
        let known = Values::new(&query.aggregates, facts);
        let values = &known.all;
        // The values are more columns of the input. Even if none of them is null, rows for another one don't have it.
        let mut all = facts.clone();
        all.columns.extend(values.iter().flat_map(|value| value.columns(facts)).map(|column| Column { bounds: Bounds { nullable: true, ..column.bounds }, ..column }));
        let aggregates = query.aggregates.iter().map(|aggregate| aggregate.of_columns(&|value| known.columns_of(value), &all)).collect();
        let query = Query { aggregates, ..query };
        let of_groups = if query.sets.is_empty() { output::facts(&query, &all) } else { query.facts_of_sets(&all) };
        let nodes = sets::tree(&query.keys, &query.sets, facts);
        // The last one has the fewest keys. Without any, it needs the most, and all others need the same so that they can be merged into it.
        let states = states(&query.only(&nodes.last().expect("there is at least one").keys).0, &all);

        let is_plain = |state: &&State| state.columns().iter().all(|number| *number < facts.columns.len());
        let plain: Vec<State> = states.iter().filter(is_plain).cloned().collect();
        // Both of them have the number of the value.
        let texts: Vec<(usize, TextOfRows)> = values.iter().enumerate().filter_map(|(number, value)| Some((number, value.different_texts()?.clone()))).collect();
        let mut distinct: Vec<Option<usize>> = (0..values.len()).filter(|number| values[*number].is_distinct()).map(Some).collect();
        // Rows without a value aren't sorted, so then something else has to know all groups.
        let has_all_groups = query.keys.is_empty() || values.iter().any(|value| !value.value.bounds_in(facts).nullable);
        let needs_others = distinct.is_empty() && !values.is_empty() && !(plain.is_empty() && has_all_groups);
        if needs_others && texts.is_empty() {
            distinct.push(None);
        }
        let keys_of = |set: &KeySet| -> Vec<Expr> { set.iter().map(|number| query.keys[*number].clone()).collect() };
        let mut first = vec![];

        // For each set of keys, those that have a part of each group for each of its values.
        let mut parts: Vec<Vec<usize>> = vec![];
        for node in &nodes {
            let mut own = vec![];
            for (number, value) in distinct.iter().enumerate() {
                let value = value.map(|value| &values[value]);
                let keys: Vec<Expr> = keys_of(&node.keys).into_iter().chain(value.map(|value| value.value.clone())).collect();
                let aggregates = match value.map(|value| &value.before) {
                    // All rows with the same value have the same ones of these.
                    Some(Before::Distinct { is_counted, others }) => is_counted.then_some(Aggregate::CountRows).into_iter().chain(others.iter().cloned().map(Aggregate::Max)).collect(),
                    _ => vec![],
                };
                let query = Query { keys: keys.clone(), sets: vec![], aggregates, having: None };
                // Everything else only has to be calculated once.
                let mut states = if number == 0 { plain.clone() } else { vec![] };
                if !query.aggregates.is_empty() {
                    let own: Vec<State> = self::states(&query, facts).into_iter().filter(|state| !states.contains(state)).collect();
                    states.extend(own);
                }
                let stored = Stored::grouped(&keys, states, facts, &[State::Rows])?;
                let new = levels.len();
                match node.from {
                    Some(from) => levels[parts[from][number]].add_parts_of(new),
                    None => first.push(new),
                }
                levels.push(Level { query, facts: facts.clone(), stored, hashing: hashing.of_grouping(new), view: None, is_part: true, is_only_about_values: number > 0, next: vec![] });
                own.push(new);
            }
            // The groups of these are sorted once they are complete. If nothing else does it, the first ones also have everything that is plain.
            for (number, (_, of)) in texts.iter().enumerate() {
                let keys: Vec<Expr> = keys_of(&node.keys).into_iter().chain([of.text.clone()]).collect();
                let present = Expr::column(keys.len() - 1, Type::Text).is_present();
                let having = Some(present).filter(|_| of.text.bounds_in(facts).nullable);
                let query = Query { keys, sets: vec![], aggregates: aggregates_for_order(of), having };
                let mut states = self::states(&query, facts);
                if needs_others && number == 0 {
                    let others: Vec<State> = plain.iter().filter(|state| !states.contains(state)).cloned().collect();
                    states.extend(others);
                }
                let stored = Stored::grouped(&query.keys, states, facts, &[State::Rows])?;
                let new = levels.len();
                match node.from {
                    Some(from) => levels[parts[from][distinct.len() + number]].add_parts_of(new),
                    None => first.push(new),
                }
                levels.push(Level { query, facts: facts.clone(), stored, hashing: hashing.of_grouping(new), view: None, is_part: true, is_only_about_values: false, next: vec![] });
                own.push(new);
            }
            parts.push(own);
        }

        let columns = |value: usize| known.columns(value).map(|number| Expr::column(number, all.columns[number].ty));
        let parts_with = |keys: &[Expr], value: Option<usize>| {
            Parts { values: value.map_or(0..0, |value| known.columns(value)), names: keys.iter().cloned().chain(value.into_iter().flat_map(columns)).collect() }
        };
        let never_zero = match &values[..] {
            // Some groups may start with rows that nothing is counted with.
            _ if values.iter().any(|value| !value.is_distinct()) => vec![],
            [of] if !of.value.bounds_in(facts).nullable => vec![State::Rows, State::Values(columns(0).take(1).collect())],
            [] | [_] => vec![State::Rows],
            // Some groups may start with a value that nothing else is counted with.
            _ => vec![],
        };
        let (mut wholes, mut ends, mut sorted): (Vec<usize>, Vec<usize>, Vec<SortedValue>) = (vec![], vec![], vec![]);
        for (number, node) in nodes.iter().enumerate() {
            let new = levels.len();
            wholes.push(new);
            if node.copies == 0 && !values.is_empty() {
                // The others are made from its parts.
                continue;
            }
            let (own, view) = if query.sets.is_empty() { (query.clone(), None) } else {
                let (own, columns) = query.only(&node.keys);
                (own, Some(View { columns, facts: of_groups.clone(), having: query.having.clone() }))
            };
            // Without keys, it exists even if there are no rows.
            let never_zero = if own.keys.is_empty() { &[][..] } else { &never_zero };
            let stored = Stored::grouped(&own.keys, states.clone(), &all, never_zero)?;
            for (part, value) in parts[number].iter().zip(&distinct) {
                levels[*part].next.push(Edge { to: new, parts: Some(parts_with(&own.keys, *value)) });
            }
            if let Some((_, of)) = texts.first().filter(|_| needs_others) {
                let names = own.keys.iter().chain([&of.text]).cloned().collect();
                levels[parts[number][distinct.len()]].next.push(Edge { to: new, parts: Some(Parts { names, values: 0..0 }) });
            }
            match node.from {
                _ if !values.is_empty() => {}
                Some(from) => levels[wholes[from]].add_parts_of(new),
                None => first.push(new),
            }
            for (value, Prepared { value: of, before }) in values.iter().enumerate() {
                let Before::Sorted(kind) = before else { continue };
                let from = texts.iter().position(|(other, _)| *other == value).map(|position| parts[number][distinct.len() + position]);
                let parts = parts_with(&own.keys, Some(value));
                // These rows have the order of floats instead.
                let parts = Parts { names: parts.names.into_iter().map(Expr::ordered).collect(), ..parts };
                sorted.push(SortedValue { value: of.clone(), kind: kind.clone(), from, parts, to: new });
            }
            levels.push(Level { query: own, facts: all.clone(), stored, hashing: hashing.of_grouping(new), view, is_part: false, is_only_about_values: false, next: vec![] });
            ends.extend(repeat_n(new, node.copies));
        }
        Ok(Added { first, values: sorted, ends, facts: of_groups })
    }

    /// Another level gets all of its groups by merging these.
    fn add_parts_of(&mut self, to: usize) {
        self.next.push(Edge { to, parts: Some(Parts { names: self.query.keys.clone(), values: 0..0 }) });
    }

    pub fn keys(&self) -> &[Expr] {
        &self.query.keys
    }

    pub fn complete(&self) -> Complete<'_> {
        Complete { query: &self.query, facts: &self.facts, stored: &self.stored, view: self.view.as_ref(), first: None }
    }

    /// Adds the rows of a table. They can also be parts of groups.
    fn over_table(&self, table: &mut Table, parts: Option<&Parts>) -> Ways<OverTable> {
        self.over(table, parts, None)
    }

    fn over(&self, table: &mut Table, parts: Option<&Parts>, early: Option<&EarlyStates>) -> Ways<OverTable> {
        self.ways(|way| {
            table.over_table(&self.stored.layout, |table| {
                let input = Input::Buffer { filtered: table.is_filtered() };
                let mut builder = Builder { source: &mut Rows { table, parts, early }, facts: &self.facts, stored: &self.stored, hashing: self.hashing };
                let mut loops = vec![builder.hashes()];
                let mut steps = Steps::default();
                let hash = steps.add(Step::BufferedHash);
                builder.row(&mut steps, hash, way);
                loops.push(steps.build(input));
                loops.extend((!self.stored.layout.texts.is_empty()).then(copy_texts));
                loops
            })
        })
    }

    /// Whether that can only be done with a table.
    fn needs_table(&self) -> bool {
        let keys = self.stored.keys.iter().map(|key| &key.expr);
        keys.chain(self.stored.states.iter().flat_map(|kept| kept.state.exprs()).map(|value| collected(value).0)).any(|expr| expr.needs_table())
    }

    fn ways<P>(&self, mut pipeline: impl FnMut(Way) -> P) -> Ways<P> {
        Ways { aggregate: pipeline(Way::Aggregate), aggregate_new: pipeline(Way::AggregateNew), partition_rows: pipeline(Way::Partition) }
    }

    /// For a state of a level that its groups go to.
    fn origin(&self, parts: Option<&Parts>, state: &State) -> Origin {
        let Some(parts) = parts else { return Origin::Values };
        let is_about_others = self.is_only_about_values && !parts.values.is_empty();
        self.stored.fields(state).filter(|_| !is_about_others).map_or_else(|| parts.origin(state), Origin::Fields)
    }

    /// The field that counts the values, if the next grouping has a single group that doesn't need anything else of them.
    fn only_counted(&self, parts: Option<&Parts>, next: &Level) -> Option<usize> {
        let parts = parts.filter(|parts| !parts.values.is_empty())?;
        let (value, name) = (self.query.keys.last()?, parts.names.get(self.query.keys.len() - 1)?);
        let mut needed = next.stored.states.iter().filter(|kept| !matches!(self.origin(Some(parts), &kept.state), Origin::None));
        let (Some(kept), None) = (needed.next(), needed.next()) else { return None };
        let is_count = kept.state == State::Values(vec![name.clone()]) && !value.bounds_in(&self.facts).nullable;
        (next.query.keys.is_empty() && is_count).then_some(kept.fields.start)
    }

    /// Goes by the number of each group, which is one of the keys of the query, instead of a hash. In a table that's too small for all of them, groups with numbers next to each other
    /// would need the same slots.
    fn number_groups(&mut self, key: usize) {
        let key = self.stored.keys.iter().position(|stored| stored.expr == self.query.keys[key]).expect("it's a column");
        let most = self.stored.keys[key].expr.bounds_in(&self.facts).max;
        if size_for(most as usize + 1, self.stored.layout.size) <= LARGEST_KNOWN {
            self.stored.numbered = Some(Numbered { key, factor: u32::MAX as i64 / (most + 1) });
        }
    }

    /// Makes its pipelines. `place` says where another level is among all groupings.
    fn grouping(&self, levels: &[Level], place: &dyn Fn(usize) -> usize, running: Option<RunningKey>) -> Grouping {
        let pipeline = |steps: Steps, input| Pipeline { layout: self.stored.layout.clone(), loops: vec![steps.build(input)], ..Pipeline::default() };
        let to_next = |Edge { to, parts }: &Edge| {
            let (next, parts, complete) = (&levels[*to], parts.as_ref(), self.complete());
            if let Some(field) = self.only_counted(parts, next) {
                return Next::Count { field };
            }
            // Parts of groups have everything already.
            if parts.is_none() && (complete.having().is_some_and(|having| having.needs_table()) || next.needs_table()) {
                let facts = complete.facts();
                let mut table = Table::new(&facts, complete.having());
                let ways = next.over_table(&mut table, None);
                let (rows, table) = output::group_table(complete, table, ways);
                return Next::Table(rows, Box::new(table));
            }
            Next::Rows(next.ways(|way| {
                let mut steps = Steps::default();
                // Whether a group passes only matters for the query.
                let groups = if parts.is_some() { Groups::new(&mut steps, Complete { view: None, ..complete }) } else { Groups::passing(&mut steps, complete) };
                let source = &mut CompleteGroups { level: self, parts, groups };
                let mut builder = Builder { source, facts: &next.facts, stored: &next.stored, hashing: next.hashing };
                let hash = builder.hash_of_row(&mut steps);
                builder.row(&mut steps, hash, way);
                Pipeline { next: Some(next.stored.layout.clone()), ..pipeline(steps, Input::Slots) }
            }))
        };
        Grouping {
            partition_groups: pipeline(self.stored.partition_groups(&self.facts, self.hashing), Input::Groups),
            merge: pipeline(self.stored.merge(&self.facts, self.hashing), Input::Groups),
            next: self.next.iter().map(|edge| (place(edge.to), to_next(edge))).collect(),
            texts: self.stored.states.iter().filter_map(|kept| if let State::Texts { separator, .. } = &kept.state { Some((kept.fields.start, separator.clone())) } else { None }).collect(),
            stage: 0,
            rows: vec![],
            // A part without any rows doesn't exist.
            is_total: self.query.keys.is_empty() && !self.is_part,
            passes_on: false,
            running: running.map(|RunningKey { key, descending }| RunningGroups {
                add: pipeline(self.stored.add(), Input::Groups),
                number: self.stored.keys.iter().find(|stored| stored.expr == self.query.keys[key]).expect("it's a column").field,
                descending,
            }),
        }
    }
}

impl Aggregate {
    /// The value that something has to happen to first, if there is one.
    fn value_before(&self) -> Option<Prepared> {
        if let Aggregate::Concat(of) = self {
            return self.sorts_values().then(|| Prepared { value: of.text.clone(), before: Before::Sorted(Sorted::Text((**of).clone())) });
        }
        if let Some((value, rank, is_distinct)) = self.ranked() {
            return Some(Prepared { value: value.clone(), before: Before::Sorted(Sorted::Ranks { ranks: vec![rank], is_distinct }) });
        }
        let is_counted = matches!(self, Aggregate::OfCounts { .. });
        let others = |value: &Expr| if let Aggregate::Distinct(of) = self { of.value().filter(|of| of.whole() == Some(value)).cloned().into_iter().collect() } else { vec![] };
        self.distinct_value().map(|value| Prepared { value: value.clone(), before: Before::Distinct { is_counted, others: others(value) } })
    }

    /// The same if that has happened already, and the values are in these columns.
    fn of_columns(&self, columns: &dyn Fn(&Prepared) -> Vec<usize>, facts: &Facts) -> Aggregate {
        let Some(value) = self.value_before() else { return self.clone() };
        let columns = columns(&value);
        let column = Expr::column(columns[0], value.value.ty);
        match self {
            Aggregate::OfCounts { of, kind } => {
                let count = Expr::column(columns[1], Type::Int64);
                let when = column.bounds_in(facts).nullable.then(|| column.clone().is_present());
                let only = |expr: Expr| {
                    let null = Expr::null(expr.ty);
                    when.clone().map_or(expr.clone(), |when| Expr::case(when, expr, null))
                };
                // Items can't be a part of a `CASE` here, so null is one of them.
                let list = |item: Expr| Aggregate::Concat(Box::new(TextOfRows { text: item, separator: ConstantText::new(b""), is_distinct: false, is_of_join: false, order: vec![], needed: None }));
                match kind {
                    OfCounts::MostOften { largest } => {
                        let order = [(count, true), (column.clone(), *largest)].map(|(expr, descending)| SortKey { expr, descending, nulls_first: false });
                        Aggregate::Best(Box::new(BestRow { value: column, order: order.into(), when }))
                    }
                    OfCounts::Values => list(of.replaced(&|part| (*part == value.value).then(|| column.clone()))),
                    OfCounts::Counts => list(Expr::of_row(RowFunction::List { of: Type::Int64, kind: ListRow::Item }, vec![count])),
                    OfCounts::Logarithms => {
                        let count = count.convert(Type::Float64);
                        Aggregate::Sum(only(Expr::float_arithmetic(Arithmetic::Multiply, count.clone(), Expr::of_float(FloatFunction::Logarithm2, count))))
                    }
                }
            }
            // There's a single row for each group.
            Aggregate::Ranked { rank: Rank::Between(_), .. } => Aggregate::Max(Expr::column(columns[0], Type::Float64)),
            Aggregate::Distinct(of) => match &**of {
                Aggregate::Ranked { rank: Rank::Between(_), .. } => Aggregate::Max(Expr::column(columns[0], Type::Float64)),
                of if let Some(piece) = of.value().filter(|of| of.whole().is_some()) => of.with_value(Expr::column(columns[1], piece.ty)),
                // All of its values are still there, and not only one.
                Aggregate::Concat(_) => of.map(&|text| text.replaced(&|part| (*part == value.value).then(|| column.clone()))),
                of => of.with_value(column),
            },
            of => of.with_value(column),
        }
    }

    fn with_value(&self, value: Expr) -> Aggregate {
        match self {
            Aggregate::Count(_) => Aggregate::Count(value),
            Aggregate::Sum(_) => Aggregate::Sum(value),
            Aggregate::LargeSum(_) => Aggregate::LargeSum(value),
            Aggregate::Average(_) => Aggregate::Average(value),
            Aggregate::Spread { kind, .. } => Aggregate::Spread { of: value, kind: *kind },
            Aggregate::Product(_) => Aggregate::Product(value),
            Aggregate::Bits { is_xor, .. } => Aggregate::Bits { of: value, is_xor: *is_xor },
            // There's only one left.
            Aggregate::Ranked { .. } | Aggregate::Concat(_) => Aggregate::Max(value),
            _ => unreachable!("it makes no difference for the others"),
        }
    }
}

/// The loop that copies the texts of new groups, before the batch goes away.
fn copy_texts() -> Loop {
    let mut steps = Steps::default();
    steps.push(Step::CopyText);
    steps.build(Input::NewTexts)
}

/// See [`Ways`].
#[derive(Clone, Copy, PartialEq)]
enum Way {
    Aggregate,
    AggregateNew,
    Partition,
}

/// Where the rows come from that are grouped.
pub trait Source {
    /// An expression of the grouping, in terms of the columns that this has.
    fn own(&self, expr: &Expr) -> Expr;

    /// Adds the steps for one that is.
    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value;

    /// Where a state for a single row comes from.
    fn origin(&self, _state: &State) -> Origin {
        Origin::Values
    }
}

pub enum Origin {
    /// It's calculated from the values of the row.
    Values,
    /// The row is a part of a group, which already has it in these fields.
    Fields(Range<usize>),
    /// The same, but these are columns.
    Columns(Vec<Expr>),
    /// It's calculated from this value of the row instead.
    Value(Expr),
    /// The row makes no difference for it.
    None,
}

impl Parts {
    /// Where a state for a single row comes from, if it isn't there already.
    fn origin(&self, state: &State) -> Origin {
        if state.columns().iter().any(|column| self.values.contains(column)) { Origin::Values } else { Origin::None }
    }

    fn own(&self, expr: &Expr) -> Expr {
        expr.in_terms_of(&self.names).expect("only keys and the value are needed")
    }
}

/// The rows of a table, which can be parts of groups.
struct Rows<'r, 't> {
    table: &'r mut Table<'t>,
    parts: Option<&'r Parts>,
    early: Option<&'r EarlyStates>,
}

impl Source for Rows<'_, '_> {
    fn own(&self, expr: &Expr) -> Expr {
        self.parts.map_or_else(|| expr.clone(), |parts| parts.own(expr))
    }

    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        self.table.expression(steps, expr)
    }

    fn origin(&self, state: &State) -> Origin {
        match self.early {
            Some(early) => early.origin(state),
            None => self.parts.map_or(Origin::Values, |parts| parts.origin(state)),
        }
    }
}

/// Those of the grouping before.
struct CompleteGroups<'a> {
    level: &'a Level,
    parts: Option<&'a Parts>,
    groups: Groups<'a>,
}

impl Source for CompleteGroups<'_> {
    fn own(&self, expr: &Expr) -> Expr {
        self.parts.map_or_else(|| expr.clone(), |parts| parts.own(expr))
    }

    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        // It's the same for all of them.
        if expr.kind == ExprKind::Place { steps.add_bounded(expr.bounds_in(&self.level.facts), |out| Step::Place { out, is_left: false }) } else { self.groups.expression(steps, expr) }
    }

    fn origin(&self, state: &State) -> Origin {
        self.level.origin(self.parts, state)
    }
}

/// Adds the steps that calculate what's kept of a single row.
pub fn states_of_row(steps: &mut Steps, source: &mut impl Source, facts: &Facts, stored: &Stored) -> Vec<Value> {
    Builder { source, facts, stored, hashing: GroupHashing::default() }.states_of_row(steps)
}

/// Makes the steps that add the rows of a source to a grouping.
struct Builder<'a, S> {
    source: &'a mut S,
    facts: &'a Facts,
    stored: &'a Stored,
    hashing: GroupHashing,
}

impl Builder<'_, Rows<'_, '_>> {
    /// The loop that filters the table and calculates hashes.
    fn hashes(&mut self) -> Loop {
        let mut steps = Steps::default();
        self.source.table.filter(&mut steps);
        let hash = self.hash_of_row(&mut steps);
        steps.push(Step::Buffer { hash: Some(hash) });
        steps.build(Input::Batch)
    }
}

impl<S: Source> Builder<'_, S> {
    fn hash_of_row(&mut self, steps: &mut Steps) -> Value {
        if let Some(numbered) = self.stored.numbered {
            let number = self.source.own(&self.stored.keys[numbered.key].expr);
            let number = self.source.expression(steps, &number);
            return numbered.hash(steps, number);
        }
        let mut hashed = |key: &Key| {
            let expr = self.source.own(&key.expr);
            if !expr.ty.is_text() {
                return (self.source.expression(steps, &expr), key.expr.stored_in(&self.facts));
            }
            // Text has a hash of its own.
            (self.source.expression(steps, &Expr::of_text(TextFunction::Hash, expr)), TextFunction::Hash.stored())
        };
        let of = self.stored.keys.iter().map(&mut hashed).collect();
        hash(steps, of, self.hashing)
    }

    /// Adds a row with this hash.
    fn row(&mut self, steps: &mut Steps, hash: Value, way: Way) {
        let mut keys = self.key_of_row(steps, hash);
        if way == Way::Partition {
            keys.extend(self.states_of_row(steps));
            return steps.push(Step::Push { hash, fields: keys });
        }
        steps.push(Step::FindGroup { hash, keys, often_new: way == Way::AggregateNew });
        self.add_to_group(steps);
    }

    /// Adds a row to the group that was found.
    fn add_to_group(&mut self, steps: &mut Steps) {
        for kept in &self.stored.states {
            if let State::Texts { value, separator } = &kept.state && let Origin::Values = self.source.origin(&kept.state) {
                // That doesn't have to become a part of its own first.
                let (text, is_item) = self.text_of_row(steps, value);
                steps.push(Step::AppendText { field: kept.fields.start, text, separator: separator.clone(), is_item });
            } else if let State::Best(of) = &kept.state {
                match self.source.origin(&kept.state) {
                    Origin::Values => {
                        let when = self.condition(steps, of.when.as_ref());
                        kept.replace_best(steps, when, &mut |steps, input| self.input(steps, input));
                    }
                    Origin::Fields(fields) => kept.merge_best(steps, fields),
                    Origin::None => {}
                    Origin::Columns(_) | Origin::Value(_) => unreachable!("rows aren't grouped early for that"),
                }
            } else if let Some(values) = self.state_of_row(steps, &kept.state) {
                self.stored.merge_state(steps, kept, values);
            }
        }
    }

    /// The key fields of the group that a row belongs to.
    fn key_of_row(&mut self, steps: &mut Steps, hash: Value) -> Vec<Value> {
        let keys: Vec<Vec<Value>> = self.stored.keys.iter().map(|key| self.numbers_of_row(steps, &key.expr)).collect();
        let nullable: Vec<bool> = self.stored.keys.iter().map(|key| key.expr.bounds_in(&self.facts).nullable).collect();
        let mut fields = vec![];
        fields.extend(self.stored.hash.map(|_| hash));
        let mut of = keys.iter().zip(&nullable).filter(|(_, nullable)| **nullable).map(|(key, _)| key[0]);
        for _ in self.stored.tags.clone() {
            let of = of.by_ref().take(NULLS_IN_TAG).collect();
            fields.push(steps.add(|out| Step::Tag { out, of }));
        }
        for (values, nullable) in keys.into_iter().zip(nullable) {
            fields.extend(values.into_iter().map(|value| or_zero(steps, value, nullable)));
        }
        fields
    }

    /// The number of an expression in the current row, or both of them if it's text.
    fn numbers_of_row(&mut self, steps: &mut Steps, expr: &Expr) -> Vec<Value> {
        numbers(self.source.own(expr)).iter().map(|number| self.source.expression(steps, number)).collect()
    }

    /// Both numbers of the text that a row adds to a group, and whether it still has to become an item for `array_agg`. Those of numbers are short texts, so they are
    /// calculated right away.
    fn text_of_row(&mut self, steps: &mut Steps, text: &Expr) -> ([Value; 2], bool) {
        let (value, is_item) = collected(text);
        if is_item && !value.ty.is_text() {
            let (ty, value) = (value.ty.stored(), self.value(steps, value));
            return ([false, true].map(|is_second| steps.add(|out| Step::Item { out, value, ty, is_second })), false);
        }
        (self.numbers_of_row(steps, value).try_into().expect("text has two numbers"), is_item)
    }

    /// All numbers of the states of a group that only has the current row.
    fn states_of_row(&mut self, steps: &mut Steps) -> Vec<Value> {
        let mut numbers = vec![];
        for kept in &self.stored.states {
            let state = match &kept.state {
                State::Best(of) if let Origin::Values = self.source.origin(&kept.state) => {
                    let when = self.condition(steps, of.when.as_ref());
                    Some(kept.only_best(steps, when, &mut |steps, input| self.input(steps, input)))
                }
                state => self.state_of_row(steps, state),
            };
            numbers.extend(state.unwrap_or_else(|| kept.fields.clone().map(|_| steps.constant(0, Type::Int64)).collect()));
        }
        numbers
    }

    /// The state of a group that only has the current row. `None` if it's the one without any rows.
    fn state_of_row(&mut self, steps: &mut Steps, state: &State) -> Option<Vec<Value>> {
        let mut other = None;
        match self.source.origin(state) {
            Origin::Values => {}
            Origin::Fields(range) => return Some(fields(steps, range)),
            Origin::Columns(columns) => return Some(columns.iter().map(|column| self.source.expression(steps, column)).collect()),
            Origin::Value(value) => other = Some(value),
            Origin::None => return None,
        }
        let value = match state {
            State::Rows => steps.constant(1, Type::Int64),
            State::Values(exprs) => {
                let mut present = vec![];
                for expr in exprs {
                    let value = self.value(steps, expr);
                    present.push(steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value }));
                }
                let all = present.into_iter().reduce(|left, right| steps.add_bounded(Type::Boolean.limits(), |out| Step::And { out, left, right }));
                all.expect("something can be null")
            }
            State::Sum(expr) | State::FloatSum(expr) => self.value_or_zero(steps, expr),
            State::Spread { values: exprs, .. } => {
                let nullable = exprs[0].bounds_in(&self.facts).nullable;
                let values: Vec<Value> = exprs.iter().map(|expr| self.value(steps, expr)).collect();
                let count = if nullable { steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value: values[0] }) } else { steps.constant(1, Type::Int64) };
                let mut fields = vec![count];
                fields.extend(values.into_iter().zip(exprs).map(|(value, expr)| or_zero(steps, value, expr.bounds_in(&self.facts).nullable)));
                let zero = steps.constant(0, Type::Int64);
                fields.resize(state.fields(self.facts).len(), zero);
                return Some(fields);
            }
            State::Product(expr) => {
                let value = self.value(steps, expr);
                // Without a value, it's 1. That's what 0 stands for.
                let one = steps.constant(1f64.to_bits() as i64, Type::Int64);
                let nullable = expr.bounds_in(&self.facts).nullable;
                let stored = steps.add_bounded(Bounds { nullable, ..Bounds::ANY }, |out| Step::Arithmetic { out, op: Arithmetic::Subtract, left: value, right: one, check: None });
                or_zero(steps, stored, nullable)
            }
            State::Bits { value, .. } => self.value_or_zero(steps, value),
            State::Halves(expr) => {
                let value = self.value_or_zero(steps, expr);
                return Some(vec![steps.add(|out| Step::Low { out, value }), steps.add(|out| Step::High { out, value })]);
            }
            State::Extreme { value: expr, largest } => {
                let bounds = expr.bounds_in(&self.facts);
                let value = match &other {
                    Some(other) => self.source.expression(steps, other),
                    None => self.value(steps, expr),
                };
                let start = steps.constant(Extreme::new(bounds, *largest).start, Type::Int64);
                let (left, right) = if *largest { (value, start) } else { (start, value) };
                let distance = steps.add_bounded(Bounds { nullable: bounds.nullable, ..Bounds::ANY }, |out| Step::Arithmetic {
                    out,
                    op: Arithmetic::Subtract,
                    left,
                    right,
                    check: None,
                });
                or_zero(steps, distance, bounds.nullable)
            }
            State::ExtremeText { value: expr, .. } => {
                let nullable = expr.bounds_in(&self.facts).nullable;
                let text = self.numbers_of_row(steps, expr).try_into().expect("text has two numbers");
                return Some(text_and_present(steps, text, nullable).to_vec());
            }
            State::Texts { value: expr, separator } => {
                let (text, is_item) = self.text_of_row(steps, expr);
                let [first, last] = [false, true].map(|is_last| steps.add(|out| Step::OnlyShort { out, text, is_last, is_item }));
                return Some(vec![first, steps.add(|out| Step::OnlyPiece { out, text, separator: separator.clone(), is_item }), last]);
            }
            State::Best(_) => unreachable!("it's calculated from more than one value"),
            State::Sketch(_) | State::Sample { .. } | State::Different(_) => unreachable!("these are only without groups"),
        };
        Some(vec![value])
    }

    /// Something that expressions are calculated from.
    fn input(&mut self, steps: &mut Steps, input: &Expr) -> Value {
        let input = if input.kind == ExprKind::Place { input.clone() } else { self.source.own(input) };
        self.source.expression(steps, &input)
    }

    /// Whether a condition is true, as 1 or 0. `None` if it always is.
    fn condition(&mut self, steps: &mut Steps, condition: Option<&Expr>) -> Option<Value> {
        let value = self.input(steps, condition?);
        let nullable = steps.bounds(value).nullable;
        Some(or_zero(steps, value, nullable))
    }

    /// If it's text, this is only the first of its numbers.
    fn value(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let expr = self.source.own(expr);
        self.source.expression(steps, &expr)
    }

    fn value_or_zero(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let value = self.value(steps, expr);
        or_zero(steps, value, expr.bounds_in(&self.facts).nullable)
    }
}

/// Steps for groups that are stored already.
impl Stored {
    /// Merges the numbers of a state into those of the group that was found.
    fn merge_state(&self, steps: &mut Steps, kept: &Kept, values: Vec<Value>) {
        if let Merge::Text { largest } = self.layout.fields[kept.fields.start].merge {
            let value = values.try_into().expect("they have three fields");
            return steps.push(Step::RaiseText { field: kept.fields.start, value, largest });
        }
        if let State::Texts { separator, .. } = &kept.state {
            let part = values.try_into().expect("they have three fields");
            return steps.push(Step::MergePieces { field: kept.fields.start, part, separator: separator.clone() });
        }
        if let Merge::Spread(kind) = self.layout.fields[kept.fields.start].merge {
            let (starts, sums) = values[1..].split_at(kind.values());
            // Those of a single row have no distance from where they start.
            let is_row = sums.iter().all(|value| steps.bounds(*value) == Bounds::constant(0));
            return steps.push(Step::MergeSpread { field: kept.fields.start, count: values[0], starts: starts.into(), sums: if is_row { vec![] } else { sums.into() } });
        }
        for (field, value) in kept.fields.clone().zip(values) {
            steps.push(match self.layout.fields[field].merge {
                Merge::Same | Merge::Text { .. } | Merge::Pieces | Merge::Sketch | Merge::Rest | Merge::Spread(_) | Merge::OfSpread | Merge::Best | Merge::OfBest | Merge::BestText => unreachable!("keys aren't merged, and the others are handled above"),
                Merge::Add => Step::Add { field, value },
                Merge::Max => Step::Raise { field, value },
                Merge::AddFloats => Step::AddFloat { field, value },
                Merge::MultiplyFloats => Step::MultiplyFloat { field, value },
                merge @ (Merge::Or | Merge::Xor) => Step::MergeBits { field, value, is_xor: merge == Merge::Xor },
            });
        }
    }

    fn partition_groups(&self, facts: &Facts, hashing: GroupHashing) -> Steps {
        let mut steps = Steps::default();
        let fields = fields(&mut steps, 0..self.layout.fields.len());
        let hash = self.hash_of_group(&mut steps, &fields, facts, hashing);
        steps.push(Step::Push { hash, fields });
        steps
    }

    fn merge(&self, facts: &Facts, hashing: GroupHashing) -> Steps {
        let mut steps = Steps::default();
        let keys = fields(&mut steps, 0..self.layout.keys);
        let hash = self.hash_of_group(&mut steps, &keys, facts, hashing);
        steps.push(Step::KeepPartition { hash });
        steps.push(Step::FindGroup { hash, keys, often_new: false });
        self.merge_states(&mut steps);
        steps
    }

    fn merge_states(&self, steps: &mut Steps) {
        for kept in &self.states {
            if let State::Best(_) = kept.state {
                kept.merge_best(steps, kept.fields.clone());
                continue;
            }
            let values = fields(steps, kept.fields.clone());
            self.merge_state(steps, kept, values);
        }
    }

    /// Adds the current group to another one, whatever their keys are.
    fn add(&self) -> Steps {
        let mut steps = Steps::default();
        steps.push(Step::OnlyGroup);
        self.merge_states(&mut steps);
        steps
    }

    /// The hash of the current group, given its key fields.
    fn hash_of_group(&self, steps: &mut Steps, key: &[Value], facts: &Facts, hashing: GroupHashing) -> Value {
        if let Some(field) = self.hash {
            return key[field];
        }
        if let Some(numbered) = self.numbered {
            return numbered.hash(steps, key[self.keys[numbered.key].field]);
        }
        let of = self.keys.iter().map(|Key { expr, field }| (key[*field], expr.stored_in(facts))).collect();
        hash(steps, of, hashing)
    }
}

/// Without any keys, there's only one group, and any hash is right.
fn hash(steps: &mut Steps, of: Vec<(Value, ColumnType)>, hashing: GroupHashing) -> Value {
    if of.is_empty() { steps.constant(0, Type::Int32) } else { steps.add(|out| Step::Hash { out, of, hashing }) }
}

/// The two numbers of a text, and 1. All of them are 0 if it's null.
pub fn text_and_present(steps: &mut Steps, [first, rest]: [Value; 2], nullable: bool) -> [Value; 3] {
    let present = steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value: first });
    [or_zero(steps, first, nullable), or_zero(steps, rest, nullable), present]
}

/// The number, and 1. Both are 0 if it's null.
pub fn number_and_present(steps: &mut Steps, value: Value, nullable: bool) -> [Value; 2] {
    let present = steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value });
    [or_zero(steps, value, nullable), present]
}

fn or_zero(steps: &mut Steps, value: Value, nullable: bool) -> Value {
    if nullable { steps.add(|out| Step::OrZero { out, value }) } else { value }
}

/// Reads fields of the current group.
fn fields(steps: &mut Steps, fields: Range<usize>) -> Vec<Value> {
    fields.map(|field| steps.add(|out| Step::Field { out, field })).collect()
}
