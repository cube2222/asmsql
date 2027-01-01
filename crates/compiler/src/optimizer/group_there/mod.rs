//! Lets a table make groups of its own rows, such as one on a server, where sending all of them would take far longer:
//!
//! ```text
//! SELECT date_trunc('month', day) AS month, count(*), sum(price * (1 - discount)) FROM sales WHERE region LIKE '%east' AND day >= '2026-01-01' GROUP BY month
//!
//! before: each of its rows  →  the filter  →  the groups
//! after:  groups that the table has made, only of rows since 2026: day, region, discount, count(*) AS n, sum(price) AS s
//!         →  SELECT date_trunc('month', day), sum(n), sum(s * (1 - discount)) FROM (that) WHERE region LIKE '%east' GROUP BY 1
//! ```
//!
//! **The table doesn't have to calculate anything.** It groups by all columns that a calculation is about, so what's calculated is the same for all rows of a group. That way, any function works, and nobody
//! needs to know whether it means the same there. Timestamps are rounded down to [what a calculation needs](Expr::rounding_of), such as the day for a month. Only a column with too many different values for that is added up there, or its smallest or largest value is looked for.
//!
//! The same group can come several times, because a server makes them for one part of its table after the other. So they are grouped once more, and everything after that stays as it is. The table that comes
//! back is one like any other, and nobody else has to know what its rows are.
//!
//! **Nobody looks at the rows again,** so a condition that the table checks has to mean exactly the same there. It has to be one [of single columns](exactly), and the table has to say that it can check it
//! exactly as we would. For all others, their columns are keys as well, and the groups are filtered.
//!
//! **Which column is added up?** For `sum(price * (1 - discount))`, it could be either of both, and the other one is a key. It's the one with the most different values, because that leaves the fewest groups.
//! If there are still too many, the table says no, and sends its rows as before.
//!
//! **In a join, the table is replaced by its groups,** and its keys include everything that it's joined by. So a group has the same matches as each of its rows, and it's known how many of these it stands for:
//!
//! ```text
//! SELECT c.country, sum(o.price * c.rate) FROM orders AS o JOIN customers AS c ON o.customer = c.id GROUP BY c.country
//!         →  SELECT c.country, sum(o.s * c.rate) FROM (groups by customer, with sum(price) AS s) AS o JOIN customers AS c ON o.customer = c.id GROUP BY c.country
//! ```
//!
//! These groups aren't stored first, so the join passes on its own keys, as for any other table. That's different from [grouping before a join](super::group_first), which is for rows that come several times.
//!
//! A sum times something can need more bits than the values of a single row. If something fails because of that, the query runs again without these groups.

mod values;

use super::{
    Optimization, Planner,
    group_first::{Before, average},
};
use crate::{
    Aggregate, Bounds, Column, Expr, Facts, Hints, JoinInput, JoinKind, JoinTree, Origin, Plan, Source, Type,
    build::filter::{conjuncts, exactly, hints_of},
    plan::{Numbering, columns_of_keys, conditions_of, type_of_missing_keys},
};
use extension::{Grouping, Partial};
use std::{fmt, ops::Range};
use values::{Groups, placed};

/// A table that can make groups of its rows.
pub trait MakesGroups: fmt::Debug + Send + Sync {
    /// See [`different`](extension::Table::different).
    fn different(&self, column: usize) -> Option<f64>;
    /// See [`is_exact`](extension::Table::is_exact).
    fn is_exact(&self, conditions: &Hints) -> bool;
    /// See [`grouped`](extension::Table::grouped).
    fn grouped(&self, wanted: &Grouping) -> Option<GroupsOfTable>;
}

/// The groups of a table, which are one more table of the statement.
pub struct GroupsOfTable {
    /// It has to be the next number after those that there are.
    pub number: usize,
    pub source: Source,
    pub facts: Facts,
}

impl Planner<'_> {
    /// For a query that would run next, because everything about it is known by then. Returns whether its table makes the groups.
    pub(super) fn group_there(&mut self, number: usize) -> bool {
        if self.options.without.contains(&Optimization::GroupingThere) || self.states[number].has_failed_groups {
            return false;
        }
        let before = &self.program.queries[number].plan;
        let found = Place::all(before).into_iter().find_map(|place| {
            let table = self.sources[place.table].groups.as_deref()?;
            let wanted = Wanted::new(before, &place, table)?;
            Some((table.grouped(&wanted.grouping)?, wanted))
        });
        let Some((GroupsOfTable { number: made, source, facts }, wanted)) = found else { return false };
        // After these columns, there can be a number for each row.
        assert!(made == self.sources.len() && facts.columns.len() >= wanted.grouping.keys.len() + wanted.grouping.partial.len(), "it's one more table, with a column for all that was asked for");
        let (before, large) = (before.clone(), wanted.large.clone());
        let plan = wanted.plan(&before, made, facts);
        // It's there now, also if nobody reads it.
        self.sources.push(source);
        if !self.set_plan_with_table(number, plan, made, &|column| large.contains(&column)) {
            return false;
        }
        let query = &self.program.queries[number];
        let before = Before::new(before.with_large_columns_of(&query.plan), query.outputs.clone());
        self.states[number].before_groups.get_or_insert(before);
        self.note(|planner| format!("query {number} lets the table make its groups: {}", planner.describe(&planner.program.queries[number].plan)));
        true
    }
}

/// A table of a query that could make groups.
struct Place<'a> {
    table: usize,
    facts: &'a Facts,
    /// If it's joined with others, its number there.
    input: usize,
    /// Its columns among those of all tables.
    own: Range<usize>,
    /// Whether an outer join can have a row without any of this table.
    can_be_missing: bool,
}

impl<'a> Place<'a> {
    /// Only if the rows are grouped next. The largest tables come first.
    fn all(plan: &'a Plan) -> Vec<Place<'a>> {
        let is_grouped = plan.operators().into_iter().find(|operator| !matches!(operator, Plan::Filter { .. })).is_some_and(|operator| matches!(operator, Plan::Aggregate { .. }));
        let mut all = match plan.source() {
            _ if !is_grouped => vec![],
            Plan::Scan { origin: Origin::Table(table), facts } => vec![Place { table: *table, facts, input: 0, own: 0..facts.columns.len(), can_be_missing: false }],
            Plan::Join { inputs, tree } => {
                let numbering = Numbering::new(inputs);
                let place = |(input, table): (usize, &'a JoinInput)| match table {
                    JoinInput::Table { origin: Origin::Table(table), facts, keeps_order: false } => {
                        Some(Place { table: *table, facts, input, own: numbering.columns_of(input), can_be_missing: tree.stands_for_rows(input)? })
                    }
                    _ => None,
                };
                inputs.iter().enumerate().filter_map(place).collect()
            }
            _ => vec![],
        };
        all.sort_by_key(|place| std::cmp::Reverse(place.facts.estimated_rows.0));
        all
    }
}

impl JoinTree {
    /// Whether a row of a table could also stand for several ones that are the same for all joins. `None` if that's not possible, because only one match counts. Otherwise, whether there can be rows
    /// without any of this table.
    fn stands_for_rows(&self, input: usize) -> Option<bool> {
        match self {
            JoinTree::Table(number) => (*number == input).then_some(false),
            JoinTree::Inner { parts, .. } => parts.iter().find_map(|part| part.stands_for_rows(input)),
            JoinTree::Other { kind: JoinKind::Best(_), .. } => None,
            JoinTree::Other { kind, left, right, .. } => match (left.stands_for_rows(input), kind) {
                (Some(can_be_missing), _) => Some(can_be_missing || kind.keeps_right()),
                (None, JoinKind::Left | JoinKind::Full) => right.stands_for_rows(input).map(|_| true),
                _ => None,
            },
        }
    }

    /// Takes out the conditions that are only about a table and decide which of its rows are there, if `is_checked` says that somebody else checks them. Also returns whether all rows that are missing then
    /// would have been missing here.
    fn without_conditions(&self, input: usize, is_own: &dyn Fn(&Expr) -> bool, is_checked: &mut dyn FnMut(&Expr) -> bool) -> (JoinTree, bool) {
        let others = |on: &Option<Expr>, is_checked: &mut dyn FnMut(&Expr) -> bool| conditions_of(on).into_iter().filter(|condition| !(is_own(condition) && is_checked(condition))).reduce(Expr::and);
        match self {
            JoinTree::Table(number) => (self.clone(), *number == input),
            JoinTree::Inner { parts, on } => {
                let parts: Vec<(JoinTree, bool)> = parts.iter().map(|part| part.without_conditions(input, is_own, is_checked)).collect();
                let has_rows = parts.iter().any(|(_, has_rows)| *has_rows);
                (JoinTree::Inner { parts: parts.into_iter().map(|(part, _)| part).collect(), on: if has_rows { others(on, is_checked) } else { on.clone() } }, has_rows)
            }
            JoinTree::Other { kind, left, right, on } => {
                let (left, of_left) = left.without_conditions(input, is_own, is_checked);
                let (right, of_right) = right.without_conditions(input, is_own, is_checked);
                // The condition of a `LEFT JOIN` decides which rows of the right side there are.
                let on = if of_right && *kind == JoinKind::Left { others(on, is_checked) } else { on.clone() };
                (JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: Box::new(right), on }, of_left && !kind.keeps_right())
            }
        }
    }
}

/// What a query asks for, and how it goes on with that.
struct Wanted {
    grouping: Grouping,
    /// Which table it was, and its columns.
    input: usize,
    own: Range<usize>,
    /// What still has to be checked, now for each group.
    filter: Option<Expr>,
    /// How the groups are joined with the other tables.
    tree: Option<JoinTree>,
    /// What the rows are grouped by after that.
    keys: Vec<Expr>,
    aggregates: Vec<Aggregate>,
    /// What each aggregate of the query is, given these.
    results: Vec<Expr>,
    /// Which columns of the groups have [128 bits](crate::large) because the same ones of the table do.
    large: Vec<usize>,
}

impl Wanted {
    /// `None` if something needs all of the rows.
    fn new(plan: &Plan, place: &Place, table: &dyn MakesGroups) -> Option<Wanted> {
        let Place { facts, input, ref own, can_be_missing, .. } = *place;
        let bounds = |number: usize| facts.of(number);
        // Conditions are about the columns of the table alone then.
        let of_table = |condition: &Expr| condition.map_columns(&|column| column - own.start);
        let (mut conditions, mut left) = (Hints::default(), vec![]);
        let mut is_checked = |condition: &Expr| match exactly(condition, &bounds).filter(|hints| table.is_exact(hints)) {
            Some(hints) => {
                conditions.add_conditions(hints);
                true
            }
            None => {
                left.push(condition.clone());
                false
            }
        };
        let operators = plan.operators();
        let Some(Plan::Aggregate { keys, sets, aggregates, .. }) = operators.iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { unreachable!("it was looked for") };
        let (filter, tree, columns) = match plan.source() {
            Plan::Join { inputs, tree } => {
                let is_own = |condition: &Expr| {
                    let columns = condition.column_numbers();
                    !columns.is_empty() && columns.iter().all(|column| own.contains(column))
                };
                let (tree_of_groups, _) = tree.without_conditions(input, &is_own, &mut |condition| is_checked(&of_table(condition)));
                (vec![], Some(tree_of_groups), columns_of(inputs, tree))
            }
            _ => {
                let filters = operators.iter().map_while(|operator| if let Plan::Filter { predicate, .. } = operator { Some(predicate) } else { None });
                let all = filters.cloned().reduce(Expr::and).map_or(vec![], |predicate| conjuncts(&predicate, &bounds).concat());
                (all.into_iter().filter(|condition| !is_checked(condition)).collect(), None, facts.columns.clone())
            }
        };
        let mut groups = Groups::new(table, &columns, own.clone(), can_be_missing, columns_of_keys(keys, sets));
        loop {
            let before = groups.keys.clone();
            let of_query = keys.iter().map(|key| groups.known(key)).collect::<Option<Vec<Expr>>>()?;
            let filter = filter.iter().map(|condition| groups.known(condition)).collect::<Option<Vec<Expr>>>()?;
            for condition in tree.iter().flat_map(|tree| tree.exprs()) {
                groups.known(condition)?;
            }
            // Without any keys, there's a result also if there are no groups.
            let can_be_empty = keys.is_empty() || !sets.is_empty();
            let results = aggregates.iter().map(|aggregate| groups.aggregate(aggregate, can_be_empty)).collect::<Option<Vec<Expr>>>()?;
            if groups.keys != before {
                groups.start_again();
                continue;
            }
            // If it's joined without any condition, each part of the table has a group, also if it has no rows.
            if tree.is_some() && groups.keys.is_empty() {
                return None;
            }
            let filter = filter.into_iter().chain(groups.has_rows()).reduce(Expr::and);
            let tree = tree.map(|tree| tree.changed(&|input| input, &|expr| groups.moved(expr)));
            let of_partial = groups.partial.iter().map(|partial| if let Partial::Min(number) | Partial::Max(number) | Partial::Sum(number) = partial { Some(*number) } else { None });
            let same = groups.keys.iter().map(|key| Some(key.column)).chain(of_partial).enumerate();
            let large = same.filter(|(_, number)| number.is_some_and(|number| facts.columns[number].ty.is_large())).map(|(place, _)| place).collect();
            // The table can still leave out rows that certainly don't match.
            let grouping = Grouping { conditions, hints: hints_of(&left, &bounds), keys: groups.keys, partial: groups.partial };
            return Some(Wanted { grouping, input, own: own.clone(), filter, tree, keys: of_query, aggregates: groups.totals, results, large });
        }
    }

    /// The same query, where the groups are this table.
    fn plan(self, before: &Plan, made: usize, facts: Facts) -> Plan {
        let operators = before.operators();
        let at = operators.iter().position(|operator| matches!(operator, Plan::Aggregate { .. })).expect("it was looked for");
        let (Plan::Aggregate { keys, sets, .. }, above) = (operators[at], &operators[at + 1..]) else { unreachable!("it's this one") };
        let first = columns_of_keys(keys, sets);
        let result = |expr: &Expr| expr.with_columns(&|column| match column.checked_sub(first) {
            Some(number) => self.results[number].clone(),
            None => Expr::column(column, if column < keys.len() { keys[column].ty } else { type_of_missing_keys(keys.len()) }),
        });
        let place = |column: usize| placed(column, &self.own, facts.columns.len());
        let moved = |expr: &Expr| expr.map_columns(&place);
        let (keys, aggregates) = (self.keys.iter().map(moved).collect(), self.aggregates.iter().map(|aggregate| aggregate.map(&moved)).collect());
        let tree = self.tree.as_ref().map(|tree| tree.changed(&|input| input, &moved));
        let input = match (before.source(), tree, &self.filter) {
            (Plan::Join { inputs, .. }, Some(tree), _) => {
                let mut inputs = inputs.clone();
                inputs[self.input] = JoinInput::Table { origin: Origin::Table(made), facts: facts.clone(), keeps_order: false };
                Plan::Join { inputs, tree }
            }
            (_, _, Some(predicate)) => Plan::Filter { input: Box::new(Plan::Scan { origin: Origin::Table(made), facts: facts.clone() }), predicate: predicate.clone() },
            _ => Plan::Scan { origin: Origin::Table(made), facts: facts.clone() },
        };
        Plan::Aggregate { input: Box::new(input), keys, sets: sets.clone(), aggregates }.then(above, &result)
    }
}

/// What's known about the columns of all inputs. Those that an outer join can leave out can be null.
fn columns_of(inputs: &[JoinInput], tree: &JoinTree) -> Vec<Column> {
    let of = |(number, input): (usize, &JoinInput)| match input {
        JoinInput::Table { facts, .. } => {
            let can_miss = tree.can_miss(number);
            facts.columns.iter().cloned().map(|column| Column { bounds: Bounds { nullable: column.bounds.nullable || can_miss, ..column.bounds }, ..column }).collect()
        }
        _ => vec![Column::new(Type::Boolean, Bounds::UNKNOWN)],
    };
    inputs.iter().enumerate().flat_map(of).collect()
}
