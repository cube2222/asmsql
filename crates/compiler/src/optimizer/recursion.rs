//! Runs a subquery that uses itself, one round after the other:
//!
//! ```text
//! query 0: SELECT id, 1 FROM parts WHERE parent IS NULL                                 the first part
//! query 1: SELECT p.id, level + 1 FROM parts AS p JOIN <last round> ON p.parent = id     what every round does
//! query 2: <all rounds>
//!
//! query 0 runs, and is stored as part 0, which has all rows so far
//! query 3: the same as query 1, but it reads part 0. It's stored as part 1, and its rows are also added to part 0
//! query 3: the same again, but it reads part 1. And so on, until there are no rows
//! part 0 takes the place of query 2
//! ```
//!
//! Query 1 never runs itself. Nothing but types is known about the last round there, so all that rules do with it is true for every round. Whatever it
//! needs that doesn't depend on the last round only runs once. The copy for a round knows all about the rows of the last one, and rules can change it again.
//!
//! Most recursions don't need that. If each new row comes from a single one of the last round, query 1 can run for all rounds at once, see [`Then::Repeat`]. It
//! stays the same then, and only the rows of the last round change. But all other tables have to be stored for that. If they are large, the first rounds are still
//! planned one by one, in case there are only a few.
//!
//! With `UNION`, a round only has the rows that aren't there yet:
//!
//! ```text
//! SELECT ... FROM <query 3> EXCEPT SELECT ... FROM <part 0>
//! ```
//!
//! Queries that have enough with a few rows are tried with those that are there whenever there are twice as many. So `LIMIT` also ends a recursion that would
//! go on forever.

use super::{Finished, For, Optimization, Part, Planner, Running, State, Then, needs::{NeedsOfTable, Rows}};
use crate::{Added, Aggregate, Compared, Comparison, Error, Expr, ExprKind, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Rounds, Query, Recursion, Side, Stored, SubqueryId, Type, plan::become_exact};
use std::{cell::RefCell, collections::{BTreeMap, BTreeSet, HashMap, HashSet}, ops::Range, time::{Duration, Instant}};

/// About how long it takes to store a row of a table and to put it into a hash table, with several threads.
const STORING_ROW: Duration = Duration::from_nanos(3);

/// Tables that take less than this are always stored, because planning a round takes about as long.
const STORING_FEW: Duration = Duration::from_micros(500);

/// If a recursion has no end, but something in it can fail, it gets this many rows to do that. That's a matter of milliseconds.
const ROWS_TO_FAIL: usize = 1 << 17;

/// The same if each round has to be planned.
const ROUNDS_TO_FAIL: usize = 100;

/// A query that may not need all rounds of the recursions that it reads.
pub(super) struct Early {
    /// The queries for these recursions, each of them once.
    recursions: Vec<usize>,
    /// How many rows its result can have at most. With as many, it has all of them.
    enough: usize,
    /// How many rows the recursions have to have before that's possible.
    least: usize,
}

impl Planner<'_> {
    /// If a query stands for all rounds of a recursion.
    pub(super) fn recursion(&self, number: usize) -> Option<Recursion> {
        if let Plan::Scan { origin: Origin::Recursion(recursion), .. } = self.program.queries[number].plan.source() { Some(*recursion) } else { None }
    }

    fn set_rounds(&mut self, number: usize, new: Rounds) {
        let Plan::Scan { origin: Origin::Recursion(recursion), .. } = self.program.queries[number].plan.source_mut() else { unreachable!("it's a recursion") };
        recursion.rounds = new;
    }

    // ---- What a round consists of ----

    /// The recursions around a query whose last round it needs, also for what it reads.
    fn last_rounds(&self, number: usize) -> BTreeSet<SubqueryId> {
        let (mut read, mut within) = (BTreeSet::new(), BTreeSet::new());
        // There can be very many ways to get to the same query.
        let (mut left, mut seen) = (vec![number], BTreeSet::from([number]));
        while let Some(number) = left.pop() {
            let plan = &self.program.queries[number].plan;
            for origin in plan.tables().into_iter().flat_map(|(origin, _)| origin.parts()) {
                match origin {
                    Origin::LastRound(recursion) => _ = read.insert(*recursion),
                    Origin::Recursion(Recursion { id, .. }) => _ = within.insert(*id),
                    _ => {}
                }
            }
            left.extend(plan.queries().into_iter().filter(|inner| seen.insert(*inner)));
        }
        // Only a recursion itself reads its last round.
        &read - &within
    }

    /// The queries that have to run in each round. Each one comes after those that it reads, so the last one is the round itself.
    fn queries_of_round(&self, next: usize) -> Vec<usize> {
        fn add(planner: &Planner, number: usize, all: &mut Vec<usize>) {
            // Another recursion that depends on this one starts again in each round.
            let is_recursion = planner.recursion(number).is_some();
            for inner in planner.program.queries[number].plan.queries() {
                if !all.contains(&inner) && (is_recursion || !planner.last_rounds(inner).is_empty()) {
                    add(planner, inner, all);
                }
            }
            all.push(number);
        }
        let mut all = vec![];
        add(self, next, &mut all);
        all
    }

    /// Those that all rounds need, and that didn't run yet.
    fn queries_for_all_rounds(&self, next: usize) -> Vec<usize> {
        let of_round = self.queries_of_round(next);
        let read: BTreeSet<usize> = of_round.iter().flat_map(|query| self.program.queries[*query].plan.queries()).collect();
        read.into_iter().filter(|query| !of_round.contains(query)).collect()
    }

    /// Makes the query for the next round, if everything else is there. Returns whether there's a new one.
    pub(super) fn start_round(&mut self, number: usize) -> bool {
        let Some(Recursion { id, next, is_distinct, rounds: Rounds::SoFar { all, last, next: None } }) = self.recursion(number) else { return false };
        if self.states[number].is_endless || self.run_at_once(number) || !self.queries_for_all_rounds(next).is_empty() {
            return false;
        }
        // There can be millions of rounds, so those of the last one have to go.
        let end = self.order().into_iter().max().map_or(0, |last| last + 1);
        self.program.queries.truncate(end);
        self.states.truncate(end);

        let mut copies: HashMap<usize, usize> = HashMap::new();
        for original in self.queries_of_round(next) {
            // A later program must not take the result of a round for the one of all rounds.
            let mut query = Query { named: None, ..self.program.queries[original].clone() };
            for (origin, facts) in query.plan.tables_mut() {
                origin.for_each(facts, &mut |origin, facts| match origin {
                    Origin::Query(inner) => *inner = copies.get(inner).copied().unwrap_or(*inner),
                    Origin::LastRound(recursion) if *recursion == id => {
                        let Finished { stored, columns, .. } = &self.results[&last];
                        *origin = Origin::Stored(last);
                        become_exact(facts, &stored.facts, &columns);
                    }
                    Origin::Recursion(Recursion { next, rounds: Rounds::First(first), .. }) => (*next, *first) = (copies[next], copies[first]),
                    _ => {}
                });
            }
            let state = self.states[original].of_copy();
            let copy = self.add(query);
            self.states[copy] = state;
            copies.insert(original, copy);
        }
        let mut round = copies[&next];
        if is_distinct {
            let known = &self.results[&all].stored.facts;
            let names = self.program.queries[number].names.clone();
            round = self.add(Query::new(Plan::without_known(round, (Origin::Stored(all), known.clone())), names));
        }
        if self.options.takes_notes {
            self.program.queries[round].label = Some(format!("{} (round {})", self.name_of_query(number), self.states[number].rounds.0 + 1));
        }
        self.set_rounds(number, Rounds::SoFar { all, last, next: Some(round) });
        self.states[number].round_started = Some(Instant::now());
        true
    }

    // ---- Running it ----

    /// If each row of a round only comes from a single one of the last round, because nothing looks at that as a whole: where this table is among those of the
    /// second part.
    fn only_last_round(&self, next: usize) -> Option<usize> {
        let plan = &self.program.queries[next].plan;
        let tables = plan.tables();
        let reads: Vec<usize> = (0..tables.len()).filter(|table| tables[*table].0.parts().iter().any(|part| matches!(part, Origin::LastRound(_)))).collect();
        let [only] = reads[..] else { return None };
        (matches!(tables[only].0, Origin::LastRound(_)) && self.queries_of_round(next) == [next] && plan.is_about_rows()).then_some(only)
    }

    /// Whether the rounds can run without planning each of them. Then the rows of the last one are the only part of the plan that changes.
    fn run_at_once(&self, number: usize) -> bool {
        let Some(Recursion { next, .. }) = self.recursion(number) else { return false };
        let is_on = !self.options.without.contains(&Optimization::RoundsAtOnce) && !self.states[number].has_single_rounds;
        let is_simple = self.only_last_round(next).is_some();
        // If something needs several recursions that may never end, these take turns.
        let is_alone = || self.order().into_iter().filter_map(|query| self.early(query)).all(|early| early.recursions.len() == 1 || !early.recursions.contains(&number));
        is_on && is_simple && !self.is_too_early(number) && is_alone()
    }

    /// Whether storing the other tables for all rounds probably takes longer than the rounds so far did. Nobody knows how many are left. So this way, it never takes much
    /// more than twice as long as the better choice.
    fn is_too_early(&self, number: usize) -> bool {
        let Some(Recursion { next, rounds: Rounds::SoFar { last, .. }, .. }) = self.recursion(number) else { return false };
        let (rounds, time) = self.states[number].rounds;
        if let Some(first) = self.options.first_rounds {
            return rounds < first;
        }
        let others = self.program.queries[next].plan.tables().into_iter().filter(|(origin, _)| !matches!(origin, Origin::LastRound(_)));
        let rows: usize = others.map(|(origin, facts)| self.rows_of(origin, facts)).sum();
        let storing = STORING_ROW.saturating_mul(rows.try_into().unwrap_or(u32::MAX));
        // A round with many rows takes about as long either way.
        let has_few = self.results[&last].stored.facts.most_rows < rows / 4;
        has_few && storing > STORING_FEW && time < storing
    }

    /// With how many rows of a recursion something may have enough of them. `None` if everything needs all of them.
    fn first_look(&self, number: usize) -> Option<usize> {
        let early = self.order().into_iter().filter_map(|query| Some((query, self.early(query)?)));
        early.filter(|(_, early)| early.recursions.contains(&number)).map(|(query, early)| early.least.max(2 * self.states[query].tried).max(1)).min()
    }

    /// Tells what's known about the rows of a recursion while it [runs](Then::Repeat). After that, there can be other parts that only need some of them.
    pub fn grew(&mut self, part: usize, all: Facts) {
        let Some(For::Rounds(number)) = self.running.get(&part).map(|running| &running.of) else { unreachable!("it's a recursion") };
        let Some(Recursion { is_distinct, rounds: Rounds::SoFar { all: result, .. }, .. }) = self.recursion(*number) else { unreachable!("its first part is done") };
        if let Some(finished) = self.results.get_mut(&result)
            && all.most_rows > finished.stored.facts.most_rows
        {
            finished.stored = Stored { facts: all, row: None, all: None };
            if !is_distinct {
                finished.unique.clear();
            }
        }
    }

    /// Whether something still needs a recursion that runs right now. Once there's going to be a new program, only the parts before that count.
    pub fn is_wanted(&self, part: usize) -> bool {
        let Some(For::Rounds(number)) = self.running.get(&part).map(|running| &running.of) else { return false };
        fn reads(planner: &Planner, query: usize, number: usize) -> bool {
            query == number || planner.program.queries[query].plan.queries().into_iter().any(|inner| reads(planner, inner, number))
        }
        let first = self.program.first.iter().map(|first| first.query).filter(|query| self.is_complete(*query));
        first.chain((!self.is_outdated).then_some(self.program.root)).any(|query| reads(self, query, *number))
    }

    /// All of its rows are there.
    pub(super) fn finish_recursion(&mut self, number: usize) {
        let Some(Recursion { rounds: Rounds::SoFar { all, .. }, .. }) = self.recursion(number) else { unreachable!("its first part is done") };
        self.finish_query(number, all);
    }

    /// The next part of a recursion that can run.
    pub(super) fn find_round(&self, number: usize, can_fail: Option<SubqueryId>, seen: &RefCell<HashSet<usize>>) -> Option<(Part, Running)> {
        let Recursion { next, is_distinct, rounds, .. } = self.recursion(number).expect("it's a recursion");
        if self.is_waiting(number) || self.states[number].is_endless {
            return None;
        }
        let find = |query: usize| self.find(query, For::Query(query), self.store(query), can_fail, seen);
        match rounds {
            Rounds::First(first) => {
                let Then::Store { types, columns, unless, adds_to, .. } = self.store(first) else { unreachable!("its result is stored") };
                self.find(first, For::Query(first), Then::Store { types, columns, unless, adds_to, grows: true }, can_fail, seen)
            }
            _ if self.failure.is_some() => None,
            Rounds::SoFar { all, last, next: None } => {
                let mut queries = self.queries_for_all_rounds(next);
                if queries.is_empty() {
                    let rows = |part: usize| self.results[&part].stored.facts.most_rows;
                    let mut plan = self.program.queries[next].plan.clone();
                    plan.last_round_comes_last();
                    let part = Part { number: self.parts, plan, names: vec![], sides: vec![], description: None, first_of_each: None, is_repeated: false, numbered: None, enough: None, counts_pairs: false, filter: None, large: None, then: Then::Repeat { all, done: rows(all) - rows(last), is_distinct, look_at: self.first_look(number), endless_after: self.endless_after(number) } };
                    return Some((part, Running { of: For::Rounds(number), columns: vec![], can_fail, rows: 0 }));
                }
                queries.sort_by_key(|query| self.likely_rows(*query));
                queries.into_iter().find_map(find)
            }
            Rounds::SoFar { all, next: Some(round), .. } => {
                let Then::Store { types, columns, .. } = self.store(round) else { unreachable!("its result is stored") };
                self.find(round, For::Query(round), Then::Store { types, columns, unless: None, adds_to: Some(all), grows: false }, can_fail, seen)
            }
        }
    }

    /// If this query was the first part or the next round of a recursion, that's one round further now. `all` is what's known about all rows together, unless
    /// these are the first ones.
    pub(super) fn finish_round(&mut self, query: usize, part: usize, all: Option<Facts>) {
        let is_it = |rounds: Rounds| matches!(rounds, Rounds::First(first) if first == query) || matches!(rounds, Rounds::SoFar { next: Some(round), .. } if round == query);
        let Some((number, Recursion { is_distinct, rounds, .. })) = (0..self.program.queries.len()).find_map(|number| Some((number, self.recursion(number).filter(|recursion| is_it(recursion.rounds))?))) else { return };
        if let Some(started) = self.states[number].round_started.take() {
            let (rounds, time) = &mut self.states[number].rounds;
            *rounds += 1;
            *time += started.elapsed();
        }
        let is_last = self.results[&part].stored.facts.most_rows == 0;
        let first = match rounds {
            Rounds::First(_) => part,
            Rounds::SoFar { all: first, .. } => {
                if let Some(facts) = all.filter(|_| !is_last) {
                    let rows = self.results.get_mut(&first).expect("it's still needed");
                    rows.stored = Stored { facts, row: None, all: None };
                    if !is_distinct {
                        rows.unique.clear();
                    }
                }
                first
            }
        };
        if let Rounds::First(_) = rounds {
            // Whatever is true for the first rows is true for all of them, see `conditions_of_first`.
            self.states[number].passed = self.states[query].passed.clone();
        }
        self.set_rounds(number, Rounds::SoFar { all: first, last: part, next: None });
        if is_last {
            self.finish_query(number, first);
        } else if let (Rounds::SoFar { .. }, Some(rows)) = (rounds, self.endless_after(number)) {
            self.states[number].is_endless = rows == 1 || self.results[&first].stored.facts.most_rows >= rows || self.states[number].rounds.0 >= ROUNDS_TO_FAIL;
        }
    }

    /// Whether a query is a part of the next round of a recursion.
    pub(super) fn is_of_round(&self, query: usize) -> bool {
        let is_within = |number: usize| {
            let Some(Recursion { rounds: Rounds::SoFar { next: Some(round), .. }, .. }) = self.recursion(number) else { return false };
            let mut left = vec![round];
            while let Some(next) = left.pop() {
                if next == query {
                    return true;
                }
                left.extend(self.program.queries[next].plan.queries());
            }
            false
        };
        self.order().into_iter().any(is_within)
    }

    // ---- Without an end ----

    /// After how many new rows a recursion certainly has no end, and has to be stopped, because something needs all of its rows. `None` if it could have one.
    ///
    /// It has none if a row makes the same number of new ones whatever is in it. Then each round has rows if the one before has some, also with other tables,
    /// because these are the same in all rounds. The columns that decide about it may also stay the same from round to round:
    ///
    /// ```text
    /// SELECT n + 1 FROM r                         one new row for each
    /// SELECT n + 1 FROM r, t WHERE t.x > 5        as many as there are in `t`. If the first round has any, so do all others
    /// SELECT n, x + 1 FROM r WHERE n < 5          if this is true for a row, it's also true for the one that comes from it
    /// ```
    ///
    /// With `UNION`, there may be no other rows at some point. And if a calculation fails, that ends it as well. There's no result either way, but if that happens
    /// soon, it says more about what's wrong.
    fn endless_after(&self, number: usize) -> Option<usize> {
        let Recursion { id, next, is_distinct, .. } = self.recursion(number)?;
        let Query { plan, outputs, .. } = &self.program.queries[next];
        if is_distinct || self.first_look(number).is_some() || self.queries_of_round(next) != [next] || !plan.is_about_rows() {
            return None;
        }
        let (tables, inputs, columns) = (plan.tables(), plan.numbers_of_tables(), plan.columns_of_tables());
        let last: Vec<usize> = (0..tables.len()).filter(|table| tables[*table].0.parts().contains(&&Origin::LastRound(id))).collect();
        if last.iter().any(|table| *tables[*table].0 != Origin::LastRound(id)) {
            return None;
        }
        let stays = |column: usize| {
            // With the name twice, a new row comes from two others.
            let [only] = last[..] else { return false };
            let same = outputs.binary_search(&(column - columns[only].start));
            same.is_ok_and(|position| self.program.queries[next].columns()[position].kind == ExprKind::Column(column))
        };
        let makes_no_difference = |column: &usize| !last.iter().any(|table| columns[*table].contains(column)) || stays(*column);
        let (is_only_about_matches, on) = match plan.source() {
            Plan::Join { tree, .. } => (tree.always_goes_on(&|input| last.iter().any(|table| inputs[*table] == input)), tree.exprs()),
            _ => (true, vec![]),
        };
        let filters = plan.operators().into_iter().filter_map(|operator| if let Plan::Filter { predicate, .. } = operator { Some(predicate) } else { None });
        if !is_only_about_matches || !filters.chain(on).all(|condition| condition.column_numbers().iter().all(makes_no_difference)) {
            return None;
        }
        let mut seen = BTreeSet::new();
        let can_fail = (0..self.program.queries[next].names.len()).any(|column| self.can_fail(next, column, &mut seen));
        Some(if can_fail { ROWS_TO_FAIL } else { 1 })
    }

    // ---- What's needed of a round ----

    /// The same as [`Self::needs_of_inputs`] for a recursion.
    pub(super) fn needs_of_rounds(&self, number: usize, recursion: Recursion) -> Vec<(usize, BTreeSet<usize>, Vec<Expr>, bool)> {
        let columns: BTreeSet<usize> = match recursion.rounds {
            Rounds::First(_) => self.columns_of_rounds(recursion, &self.states[number].needs.columns),
            // The others have to fit to these.
            Rounds::SoFar { all, .. } => self.results[&all].columns.iter().copied().collect(),
        };
        // How often a row comes only doesn't matter before those that are known are left out.
        let needs = |query: usize| {
            let conditions = if recursion.rounds == Rounds::First(query) { self.conditions_of_first(number, recursion.next) } else { vec![] };
            (query, columns.clone(), conditions, !recursion.is_distinct || query != recursion.next)
        };
        Origin::Recursion(recursion).queries().into_iter().map(needs).collect()
    }

    /// What has to be true for the first rows of a recursion. In general, that's nothing, because a row that nobody needs can lead to others that somebody does. But if
    /// each round passes on a column as it is, all rows that come from the same first one have the same value there:
    ///
    /// ```text
    /// SELECT id FROM r WHERE start = 5    with r (start, id) AS (SELECT id, id FROM parts UNION ALL SELECT start, p.id FROM r JOIN parts AS p ON p.parent = r.id)
    /// ```
    fn conditions_of_first(&self, number: usize, next: usize) -> Vec<Expr> {
        let is_on = !self.options.without.contains(&Optimization::EarlyConditions);
        let (Some(table), Some(needed)) = (self.only_last_round(next).filter(|_| is_on), self.states[number].needs.rows.condition(&Rows::all())) else { return vec![] };
        let Query { plan, outputs, .. } = &self.program.queries[next];
        let first = plan.columns_of_tables()[table].start;
        let is_same = |column: &usize| outputs.binary_search(column).is_ok_and(|position| self.program.queries[next].columns()[position].kind == ExprKind::Column(first + column));
        needed.conjuncts().into_iter().filter(|condition| condition.column_numbers().iter().all(is_same)).cloned().collect()
    }

    /// The columns that every round has to have so that these ones are there in the end.
    fn columns_of_rounds(&self, Recursion { id, next, is_distinct, .. }: Recursion, needed: &BTreeSet<usize>) -> BTreeSet<usize> {
        if is_distinct {
            // All of them decide about which rows are the same.
            return (0..self.program.queries[next].names.len()).collect();
        }
        // An error can be the only thing that ends a recursion, so what can fail isn't left out.
        let mut all: BTreeSet<usize> = needed.iter().copied().chain((0..self.program.queries[next].names.len()).filter(|column| self.can_fail(next, *column, &mut BTreeSet::new()))).collect();
        loop {
            let before = all.len();
            all.extend(self.columns_of_last_round(next, &all, id));
            if all.len() == before {
                return all;
            }
        }
    }

    /// Whether calculating a column of a query can fail, also in the queries that it reads. `seen` has the columns that were looked at already, by the numbers of their
    /// queries, because there can be very many ways to get to one.
    fn can_fail(&self, number: usize, column: usize, seen: &mut BTreeSet<(usize, usize)>) -> bool {
        if !seen.insert((number, column)) {
            return false;
        }
        let query = &self.program.queries[number];
        let Ok(position) = query.outputs.binary_search(&column) else { return false };
        // Aggregates and window functions only have values of the round itself, so they don't end anything.
        let Some(expr) = query.plan.before_grouping(Expr::column(position, query.columns()[position].ty)) else { return false };
        let of_table = |((origin, _), columns): ((&Origin, &Facts), Range<usize>)| expr.column_numbers().range(columns.clone()).any(|column| self.origin_can_fail(origin, column - columns.start, seen));
        expr.is_fallible() || query.plan.tables().into_iter().zip(query.plan.columns_of_tables()).any(of_table)
    }

    fn origin_can_fail(&self, origin: &Origin, column: usize, seen: &mut BTreeSet<(usize, usize)>) -> bool {
        match origin {
            Origin::Query(query) => self.can_fail(*query, column, seen),
            Origin::Union { sides, .. } => sides.iter().any(|side| {
                let expr = &side.columns[column];
                expr.is_fallible() || expr.column_numbers().into_iter().any(|column| self.origin_can_fail(&side.origin, column, seen))
            }),
            Origin::Unnested(of) => {
                let rows = of.side.columns.len();
                let exprs = match of.added {
                    _ if column < rows => &of.side.columns[column..=column],
                    Added::Lists => of.lists.get(column - rows..=column - rows).unwrap_or(&[]),
                    Added::Series(_) | Added::Months(..) => &of.lists,
                };
                exprs.iter().any(|expr| expr.is_fallible() || expr.column_numbers().into_iter().any(|column| self.origin_can_fail(&of.side.origin, column, seen)))
            }
            _ => false,
        }
    }

    /// The columns of the last round that some columns of the next one need.
    fn columns_of_last_round(&self, next: usize, needed: &BTreeSet<usize>, id: SubqueryId) -> BTreeSet<usize> {
        let mut found = BTreeSet::new();
        // Each query comes after all that read it, so that it's only looked at once.
        let mut needs = BTreeMap::from([(next, needed.clone())]);
        for number in self.order_of([next]).into_iter().rev() {
            // Others can't need anything of this recursion, not even if they are recursions themselves.
            let Some(needed) = needs.remove(&number).filter(|_| self.last_rounds(number).contains(&id)) else { continue };
            if let Some(recursion) = self.recursion(number) {
                let needed = self.columns_of_rounds(recursion, &needed);
                Origin::Recursion(recursion).queries().into_iter().for_each(|inner| needs.entry(inner).or_default().extend(&needed));
                continue;
            }
            let query = &self.program.queries[number];
            let mut plan = query.plan.clone();
            plan.keep_columns(&query.positions_of(&needed));
            for NeedsOfTable { origin, columns, .. } in plan.needs_of_tables(vec![vec![]; plan.tables().len()]) {
                match origin {
                    Origin::LastRound(recursion) if *recursion == id => found.extend(columns),
                    Origin::Query(inner) => needs.entry(*inner).or_default().extend(columns),
                    _ => {}
                }
            }
        }
        found
    }

    // ---- Stopping early ----

    /// Whether a query may have enough with some of the rounds that it reads.
    pub(super) fn early(&self, number: usize) -> Option<Early> {
        let (query, state) = (&self.program.queries[number], &self.states[number]);
        let mut recursions: Vec<usize> = query.plan.queries().into_iter().filter(|inner| self.recursion(*inner).is_some()).collect();
        recursions.sort();
        recursions.dedup();
        if recursions.is_empty() || query.first_of_each.is_some() || query.is_repeated || query.numbered.is_some() || state.most.is_some() {
            return None;
        }
        let (offset, enough) = query.plan.rows_that_stay(&|origin| self.is_growing(origin))?;
        // Joins and lists can have more rows than what they read.
        let has_more = matches!(query.plan.source(), Plan::Join { .. } | Plan::Scan { origin: Origin::Unnested(_), .. });
        let least = if has_more { 0 } else { offset.saturating_add(enough) };
        Some(Early { recursions, enough, least })
    }

    /// Whether more rows can come at the end of a table.
    fn is_growing(&self, origin: &Origin) -> bool {
        origin.queries().into_iter().any(|inner| self.recursion(inner).is_some())
    }

    fn rows_so_far(&self, recursion: usize) -> usize {
        if let Some(Recursion { rounds: Rounds::SoFar { all, .. }, .. }) = self.recursion(recursion) { self.results[&all].stored.facts.most_rows } else { 0 }
    }

    /// What runs next for such a query, once everything else that it reads is there.
    pub(super) fn find_early(&self, number: usize, Early { recursions, enough, least }: Early, of: For, then: Then, can_fail: Option<SubqueryId>, seen: &RefCell<HashSet<usize>>) -> Option<(Part, Running)> {
        let is_there = recursions.iter().all(|recursion| matches!(self.recursion(*recursion), Some(Recursion { rounds: Rounds::SoFar { .. }, .. })));
        let (rows, tried) = (recursions.iter().map(|recursion| self.rows_so_far(*recursion)).sum::<usize>(), self.states[number].tried);
        let is_worth_it = rows >= least && rows >= 2 * tried || self.failure.is_some();
        if !(is_there && is_worth_it && rows > tried) {
            // The one with the fewest rows, so that all of them go on.
            let next = recursions.into_iter().min_by_key(|recursion| self.rows_so_far(*recursion)).expect("there's at least one");
            return self.find_round(next, can_fail, seen);
        }
        let mut plan = self.program.queries[number].plan.clone();
        plan.tables_mut().into_iter().for_each(|(origin, facts)| self.stop_here(origin, facts));
        let columns = self.program.queries[number].outputs.clone();
        let part = Part { number: self.parts, plan, names: vec![], sides: vec![], description: None, first_of_each: None, is_repeated: false, numbered: None, enough: Some(enough), counts_pairs: false, filter: None, large: None, then };
        Some((part, Running { of, columns, can_fail, rows }))
    }

    /// Only reads the rows that are there so far. Those that come after them would come later in any case.
    fn stop_here(&self, origin: &mut Origin, facts: &mut Facts) {
        match origin {
            Origin::Query(inner) if let Some(Recursion { rounds: Rounds::SoFar { all, .. }, .. }) = self.recursion(*inner) => {
                let Finished { stored, columns, .. } = &self.results[&all];
                *origin = Origin::Stored(all);
                become_exact(facts, &stored.facts, &columns);
            }
            Origin::Union { sides, .. } => {
                if let Some(growing) = sides.iter().position(|side| self.is_growing(&side.origin)) {
                    sides.truncate(growing + 1);
                    let Side { origin, facts, .. } = &mut sides[growing];
                    self.stop_here(origin, facts);
                }
            }
            Origin::Unnested(of) => {
                let Side { origin, facts, .. } = &mut of.side;
                self.stop_here(origin, facts);
            }
            _ => {}
        }
    }

    /// An error in a round only counts if the rows before it weren't enough for everything. Returns it if there's nothing that could still have enough.
    pub(super) fn take_failure(&mut self) -> Result<(), Error> {
        if self.running.is_empty() { self.failure.take().map_or(Ok(()), Err) } else { Ok(()) }
    }
}

impl State {
    /// For a copy of a query. Whatever goes by what's known about its tables is found out again.
    fn of_copy(&self) -> State {
        State {
            passed: self.passed.clone(),
            is_as_early_as_possible: self.is_as_early_as_possible.clone(),
            narrowed_by: self.narrowed_by.clone(),
            is_separate: self.is_separate,
            has_tried_outer: self.has_tried_outer,
            ..State::new(None)
        }
    }
}

impl Origin {
    /// Itself, or the tables that it's made of.
    pub(super) fn parts(&self) -> Vec<&Origin> {
        match self {
            Origin::Union { sides, .. } => sides.iter().flat_map(|side| side.origin.parts()).collect(),
            Origin::Unnested(of) => of.side.origin.parts(),
            origin => vec![origin],
        }
    }
}

impl Plan {
    /// Makes sure that a join looks up the rows of the last round in all other tables, and not the other way around.
    fn last_round_comes_last(&mut self) {
        if let Plan::Join { inputs, .. } = self.source_mut() {
            for input in inputs {
                if let JoinInput::Table { origin: Origin::LastRound(_), keeps_order, .. } = input {
                    *keeps_order = true;
                }
            }
        }
    }

    /// The different rows of a query that a table doesn't have yet. Both have the same columns.
    fn without_known(query: usize, (known, facts): (Origin, Facts)) -> Plan {
        let types: Vec<Type> = facts.columns.iter().map(|column| column.ty).collect();
        let columns = |first: usize| types.iter().enumerate().map(move |(number, ty)| Expr::column(first + number, *ty));
        let side = |number: i64, origin: Origin, facts: Facts| {
            Side { origin, facts, filter: None, columns: [Expr::constant(number, Type::Int32)].into_iter().chain(columns(0)).collect() }
        };
        let sides = vec![side(0, Origin::Query(query), Facts::unknown(types.iter().copied())), side(1, known, facts)];
        let of_both = Facts::unknown([Type::Int32].into_iter().chain(types.iter().copied()));
        let rows = Plan::Scan { origin: Origin::Union { sides, compared: Some(Compared::WithFirst) }, facts: of_both };
        let groups = Plan::Aggregate { input: Box::new(rows), keys: columns(1).collect(), sets: vec![], aggregates: vec![Aggregate::Max(Expr::column(0, Type::Int32))] };
        let is_new = Expr::compare(Comparison::Eq, Expr::column(types.len(), Type::Int32), Expr::constant(0, Type::Int32));
        Plan::Project { input: Box::new(groups.filtered(Some(is_new))), columns: columns(0).collect() }
    }

    /// If there's a limit, how many rows it skips, and how many it returns at most. Only if rows that are there once can't go away when a table gets more of them.
    fn rows_that_stay(&self, is_growing: &dyn Fn(&Origin) -> bool) -> Option<(usize, usize)> {
        let operators = self.operators();
        let [below @ .., Plan::Limit { offset, rows: Some(rows), .. }, Plan::Project { .. }] = &operators[..] else { return None };
        let only_adds = |operator: &&Plan| match operator {
            Plan::Filter { .. } => true,
            // Different rows stay different.
            Plan::Aggregate { keys, sets, aggregates, .. } => !keys.is_empty() && sets.is_empty() && aggregates.is_empty(),
            _ => false,
        };
        let is_possible = below.iter().all(only_adds) && match self.source() {
            Plan::Join { tree, .. } => {
                let (tables, numbers) = (self.tables(), self.numbers_of_tables());
                tree.only_adds(&|input| numbers.iter().position(|number| *number == input).is_some_and(|table| is_growing(tables[table].0)))
            }
            _ => true,
        };
        is_possible.then_some((*offset, *rows))
    }
}

impl JoinTree {
    /// Whether these joins have rows for any number of rows in some tables if they have some for one of them, as long as no condition is about these.
    fn always_goes_on(&self, is_growing: &dyn Fn(usize) -> bool) -> bool {
        let grows = |tree: &JoinTree| tree.tables().into_iter().any(is_growing);
        match self {
            JoinTree::Table(_) => true,
            JoinTree::Inner { parts, .. } => parts.iter().all(|part| part.always_goes_on(is_growing)),
            JoinTree::Other { kind, left, right, .. } => left.always_goes_on(is_growing) && (!grows(right) || *kind == JoinKind::Semi && right.always_goes_on(is_growing)) && (!kind.keeps_right() || !grows(left)),
        }
    }

    /// Whether more rows in some tables can't take away any that these joins had before.
    fn only_adds(&self, is_growing: &dyn Fn(usize) -> bool) -> bool {
        let grows = |tree: &JoinTree| tree.tables().into_iter().any(is_growing);
        match self {
            JoinTree::Table(_) => true,
            JoinTree::Inner { parts, .. } => parts.iter().all(|part| part.only_adds(is_growing)),
            JoinTree::Other { kind: JoinKind::Semi, left, right, .. } => left.only_adds(is_growing) && right.only_adds(is_growing),
            JoinTree::Other { kind, .. } if kind.keeps_right() => !grows(self),
            JoinTree::Other { left, right, .. } => left.only_adds(is_growing) && !grows(right),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Origin, Plan, Recursion, Rounds, optimizer::tests::{program, shape}};

    /// What becomes of the first part of the only recursion in a statement.
    fn first(sql: &str) -> String {
        let program = program(&format!("WITH RECURSIVE {sql}"));
        let first = program.queries.iter().find_map(|query| match query.plan.source() {
            Plan::Scan { origin: Origin::Recursion(Recursion { rounds: Rounds::First(first), .. }), .. } => Some(*first),
            _ => None,
        });
        shape(&program, first.unwrap())
    }

    #[test]
    fn conditions_about_what_stays_the_same_are_checked_first() {
        let r = |select: &str| first(&format!("r (start, id) AS (SELECT k, k FROM a UNION ALL SELECT start, b.x FROM r JOIN b ON b.k = r.id) {select}"));
        assert_eq!(r("SELECT id FROM r WHERE start = 5"), "Scan Filter Project");
        assert_eq!(r("SELECT id FROM r WHERE start = 5 AND id > 3"), "Scan Filter Project");
        assert_eq!(r("SELECT id FROM r WHERE start = 5 UNION ALL SELECT id FROM r WHERE start = 7"), "Scan Filter Project");
        // These rows can lead to others that are needed.
        assert_eq!(r("SELECT id FROM r WHERE id = 5"), "Scan Project");
        assert_eq!(r("SELECT id FROM r WHERE start = 5 OR id = 3"), "Scan Project");
        assert_eq!(r("SELECT id FROM r WHERE start = 5 UNION ALL SELECT start FROM r"), "Scan Project");
        // The name twice, and a round that isn't only about single rows.
        let first_of = |step: &str| first(&format!("r (start, id) AS (SELECT k, k FROM a UNION ALL {step}) SELECT id FROM r WHERE start = 5"));
        assert_eq!(first_of("SELECT start, id + 1 FROM r WHERE id < 10"), "Scan Filter Project");
        assert_eq!(first_of("SELECT p.start, q.id FROM r AS p JOIN r AS q ON p.id = q.start"), "Scan Project");
        assert_eq!(first_of("(SELECT start, id + 1 FROM r ORDER BY id LIMIT 5)"), "Scan Project");
        assert_eq!(first_of("SELECT start + 1, id FROM r WHERE start < 5"), "Scan Project");
    }
}
