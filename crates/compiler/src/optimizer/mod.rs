//! Plans a statement, and plans the rest of it again after each part that has run, when more is known.
//!
//! ```text
//! front end ──→ `Program` ──→ rules, until nothing changes ──→ the next part ──→ whoever runs it ─┐
//!                                ↑                                                                │
//!                                └─────────────── what's known about its result ──────────────────┘
//! ```
//!
//! A part is a query whose inputs are all there. Its result can be stored for other queries, or become a constant, or it's the result of the
//! statement. Constants are put in by the front end, so there's a new program for them. That way, they are the same as if someone had typed
//! them.
//!
//! Rules rely on two things, and both of them get better while the statement runs:
//!
//! - **[`Facts`] go up,** from tables to the result. They are next to each input of a plan, and say what's true for all of its rows.
//! - **[`Needs`] go down,** from the result to the tables. They say what everything that reads the result of a query needs of it.
//!
//! What to change is up to [rules](rules), one for each kind of change. The order of joins has a [rule of its own](joins), because it's asked
//! again within a part.

mod best_rows;
mod columns;
mod combined;
mod conditions;
mod duplicates;
mod empty;
mod endless;
mod explain;
pub mod extremes;
mod file_filters;
mod group_first;
mod group_there;
mod helpers;
mod in_vain;
pub mod joins;
mod inline;
mod large_decimals;
mod late;
mod merge;
mod narrow;
mod needs;
mod outer_first;
mod pairs;
mod read_late;
mod record;
mod recursion;
mod rules;
mod sides;
mod single;
mod sketches;
mod sort_there;
mod source;
mod through;
mod uuid_keys;

pub use explain::explain;
pub use file_filters::filters_of_files;
pub use group_first::{GroupingTables, KeyCount, ManyPairs};
pub use helpers::{CanHelp, MadeTable};
pub use read_late::Later;
pub use in_vain::AddedFilter;
pub use record::{Decision, Description, GaveUp, short_names};
pub use rules::Optimization;
pub use source::Source;

use crate::{Error, Expr, ExprKind, Facts, First, FirstOfEach, Known, Named, Origin, Plan, Program, Query, Result, SubqueryId, Type, Wanted, plan::become_exact};
use endless::Check;
use joins::Connections;
pub use large_decimals::LargePlan;
use narrow::Attempt;
use duplicates::Unique;
use needs::{Needs, Rows};
use std::{cell::RefCell, collections::{BTreeSet, HashMap, HashSet}, time::{Duration, Instant}};

/// Makes a program, given what's known about the subqueries of a statement.
pub type FrontEnd<'a> = dyn Fn(&Known) -> Result<Program> + 'a;

/// How statements are optimized. Anything but the default is only for tests.
#[derive(Clone, Debug, Default)]
pub struct OptimizerOptions {
    pub filters: SubqueryFilters,
    pub pairs: ComparingPairs,
    pub between: Linking,
    pub grouping: GroupingTables,
    /// Whether subqueries that depend on the query around them always run for just the values that the outer rows have, instead of all of their
    /// own keys.
    pub only_outer_values: bool,
    /// What it does without.
    pub without: BTreeSet<Optimization>,
    /// How often tables are grouped for a query before they are joined. If it would happen more often, the query runs without any of these groups. `None` is far more than any needs, so it
    /// only matters if something undoes that each time.
    pub most_grouped: Option<usize>,
    /// How many rounds of a recursion are planned one by one, before all others [run at once](Then::Repeat). `None` decides that by how long they take.
    pub first_rounds: Option<usize>,
    /// How many bits groups keep at most of a [best row](Optimization::BestRows). If it's larger, it's read again, or the rows are sorted. `None` is a good number.
    pub most_kept: Option<usize>,
    /// How many rows there have to be at least so that [`Sketch`](crate::Sketch) counts their different values, if an approximate count is asked for. `None` is a good number.
    pub sketch_from: Option<usize>,
    /// Whether all decimals with more than 18 digits have [128 bits](crate::large), also if 64 are enough. For tests.
    pub only_large_decimals: bool,
    /// The same for intervals.
    pub only_large_intervals: bool,
    /// Whether to say what it decided, see [`Planner::take_decisions`], and what each part does.
    pub takes_notes: bool,
}

/// Whether tables of the outer query filter a subquery that has the same key, and one side of `INTERSECT` or `EXCEPT` the other one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum SubqueryFilters {
    Never,
    /// If a table has a condition that leaves few of its rows, and isn't larger than the tables of the subquery. For the others, if one side has
    /// far fewer rows.
    #[default]
    Adaptive,
    Always,
}

/// When all pairs of rows from some tables are compared before these are joined with others.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ComparingPairs {
    /// If they would be compared many times otherwise.
    #[default]
    Adaptive,
    /// Always, but it's in vain if more pairs than this match.
    UpTo(usize),
}

/// When a subquery that connects two tables becomes [a table between them](Optimization::TablesBetween).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Linking {
    /// If there are far more pairs than rows in the subquery.
    #[default]
    Adaptive,
    Always,
}

/// Something that can run now, because all that it reads is there.
#[derive(Debug)]
pub struct Part {
    /// Tells it apart from all others of the statement. If its result is stored, that's what it's called in [`Origin::Stored`].
    pub number: usize,
    pub plan: Plan,
    /// What its tables are called, in the order of [`Plan::tables`]. And for the record of a statement, the same for the sides of a `UNION ALL`.
    pub names: Vec<String>,
    pub sides: Vec<Vec<String>>,
    /// For the record of a statement, if there is one.
    pub description: Option<Description>,
    /// See [`Query`].
    pub first_of_each: Option<FirstOfEach>,
    pub is_repeated: bool,
    pub numbered: Option<usize>,
    /// If it only reads some of the rows that a table will have. With fewer rows than this, the result isn't complete, and it has to run again with more of them.
    pub enough: Option<usize>,
    /// Whether its joins should count their pairs, because there's [another way](Outcome::ManyPairs) if there are too many.
    pub counts_pairs: bool,
    /// If its joins only add a filter, which may be [in vain](Outcome::InVain).
    pub filter: Option<AddedFilter>,
    /// How it runs if its joins can return too many rows for sums with 64 bits. Whoever runs it has to [say so](Planner::has_large_decimals).
    pub large: Option<LargePlan>,
    pub then: Then,
}

/// What happens with the rows of a part.
#[derive(Debug)]
pub enum Then {
    /// They are the result of the statement. These are the names and types of the columns, where a struct is a single one.
    Return(Vec<(String, Type)>),
    /// They become a table with columns of these types. The plan only makes some of them, which have these numbers. If there are as many rows as
    /// in `unless`, nobody needs it. With `adds_to`, they are also added at the end of the result of another part, which has the same columns. That one is the first part of a recursion, and
    /// has `grows`.
    Store { types: Vec<Type>, columns: Vec<usize>, unless: Option<usize>, adds_to: Option<usize>, grows: bool },
    /// The plan is what every round of a recursion does, and reads the [last one](Origin::LastRound). It runs again and again, and its rows are added to the
    /// result `all`, which has the ones so far. The first `done` of these aren't from the last round. With `is_distinct`, only rows that aren't there yet are
    /// added. Once there are as many as in `look_at`, something may have enough of them, see [`Planner::grew`]. If it gets as many new ones as in `endless_after`,
    /// it never ends, and that's an error.
    Repeat { all: usize, done: usize, is_distinct: bool, look_at: Option<usize>, endless_after: Option<usize> },
    /// They say what a subquery stands for.
    /// The type is that of its value.
    Constant(Wanted, Type),
}

/// What became of a part.
#[derive(Debug)]
pub enum Outcome {
    Stored(Stored),
    /// There were too many rows.
    TooMany,
    /// There weren't [enough](Part::enough).
    TooFew,
    /// All rounds of a recursion are done.
    Repeated,
    /// Its rounds can't run at once, so each one has to be planned. Nothing has changed yet.
    NotAtOnce,
    /// Its joins would make far more pairs than there are rows.
    ManyPairs(ManyPairs),
    /// Its [filter](Part::filter) costs more than it saves.
    InVain,
    /// Nobody needs it anymore.
    Unneeded,
    Constant(Expr),
}

/// What's known about a result that is stored.
#[derive(Clone, Debug)]
pub struct Stored {
    pub facts: Facts,
    /// If it's a single row, its values. Only if these can be used as constants.
    pub row: Option<Vec<Expr>>,
    /// If its rows were added to those of another part, what's known about all of them.
    pub all: Option<Facts>,
}

pub struct Planner<'a> {
    front_end: &'a FrontEnd<'a>,
    options: &'a OptimizerOptions,
    sources: Vec<Source>,
    known: Known,
    /// Whether more is known by now than when the program was made.
    is_outdated: bool,
    /// What's left of the statement.
    program: Program,
    /// For each query.
    states: Vec<State>,
    /// How many tables all `UNION ALL`s of the program had at first.
    sides: usize,
    /// The parts that aren't done yet.
    running: HashMap<usize, Running>,
    /// How many parts there were so far.
    parts: usize,
    /// The results that are stored.
    results: HashMap<usize, Finished>,
    named: HashMap<Named, Reusable>,
    /// What turned out to have too many rows to filter anything with them.
    large: Vec<(Plan, usize)>,
    /// Why a recursion can't go on. That only matters if something needs more than the rounds before that.
    failure: Option<Error>,
    /// What decides whether something needs a recursion that has no end.
    check: Option<Check>,
    /// Whether there are values that fail because they need one.
    has_endless: bool,
    decisions: Vec<Decision>,
    /// What the results of parts are called, and their columns. Only if it says what it does.
    labels: HashMap<usize, String>,
    names_of_parts: HashMap<usize, Vec<String>>,
    /// See [`Planner::was_step`].
    steps: HashMap<usize, usize>,
}

/// What's known about a query, apart from the query itself.
struct State {
    needs: Needs,
    /// How its tables are connected, if it has a join. `None` if that isn't known yet.
    connections: Option<Connections>,
    /// Which of its rows it still returns. Nobody needs the others.
    passed: Rows,
    /// Conditions about groups or windows that can't be checked any earlier.
    is_as_early_as_possible: Vec<Expr>,
    /// The stored results in which all of its rows have a match, for the same reason.
    narrowed_by: Vec<usize>,
    /// The one of these that can be [left out](in_vain) again.
    added_filter: Option<usize>,
    /// How many rows the smallest one had that was left out.
    in_vain: Option<usize>,
    /// A result from before the program that could take its place. Whether it has everything that's needed is only known once the program can't get better
    /// anymore.
    before: Option<usize>,
    /// Whether it's a part of a join that has to run on its own.
    is_separate: bool,
    /// If it only runs on its own to see whether it has few rows, how many are too many. Then the others don't need it after all.
    most: Option<usize>,
    /// Whether the tables around its subqueries have a query of their own already, or don't need one.
    has_tried_outer: bool,
    /// Whether it only compares pairs for another one, which has to do that itself if there are too many.
    compares_pairs: bool,
    /// Whether that was in vain, so that it compares all pairs on its own.
    compares_together: bool,
    /// Whether subqueries have become [tables between others](Optimization::TablesBetween).
    has_between: bool,
    /// If it only has the groups of some tables, the query that joins these with others, what that was before, and its inputs that are grouped here.
    groups_for: Option<(usize, group_first::Before, Vec<usize>)>,
    /// What that one was before there were any groups, and whether it has gone back to that because a value failed.
    before_groups: Option<group_first::Before>,
    has_failed_groups: bool,
    /// How often tables were grouped for it, also by those that do that for it.
    grouped: usize,
    /// A table with a filter whose rows are needed before it's decided about groups.
    reads_first: Option<usize>,
    /// The inputs that turned out to have too many groups.
    failed_groups: Vec<Vec<usize>>,
    /// If its joins would make far too many pairs, what they found out. And whether there's nothing better.
    pairs: Option<ManyPairs>,
    has_many_pairs: bool,
    /// With how many rows of recursions it has been tried in vain.
    tried: usize,
    /// If only its joins can say whether 64 bits are enough for its decimals, how it runs if they aren't.
    large: Option<large_decimals::Large>,
    /// If it's a recursion, whether each round has to be planned.
    has_single_rounds: bool,
    /// How many rounds were planned, how long they took together, and when the last one started.
    rounds: (usize, Duration),
    round_started: Option<Instant>,
    /// If it's a recursion, whether it has no end.
    is_endless: bool,
    /// Rows that were looked for already, see [`Check`].
    checked: Vec<Plan>,
    /// If it's about [periods](combined), how long they are.
    length_of_periods: Option<combined::Length>,
}

impl State {
    fn new(before: Option<usize>) -> Self {
        State { needs: Needs::default(), connections: None, passed: Rows::all(), is_as_early_as_possible: vec![], narrowed_by: vec![], added_filter: None, in_vain: None, before, is_separate: false, most: None, has_tried_outer: false, compares_pairs: false, compares_together: false, has_between: false, groups_for: None, before_groups: None, has_failed_groups: false, grouped: 0, reads_first: None, failed_groups: vec![], pairs: None, has_many_pairs: false, tried: 0, large: None, has_single_rounds: false, rounds: (0, Duration::ZERO), round_started: None, is_endless: false, checked: vec![], length_of_periods: None }
    }
}

/// What's left of a query once it has run.
struct Finished {
    stored: Stored,
    /// The numbers of the columns that it has.
    columns: Vec<usize>,
    /// See [`Planner::unique_columns`].
    unique: Vec<Unique>,
}

/// A result that another program can use as well.
struct Reusable {
    part: usize,
    /// Which rows it has.
    rows: Rows,
}

struct Running {
    of: For,
    /// The columns that it makes.
    columns: Vec<usize>,
    /// The subquery that has to run in another way if this fails.
    can_fail: Option<SubqueryId>,
    /// How many rows of recursions it reads if these aren't finished yet.
    rows: usize,
}

/// Why a part runs.
enum For {
    Result,
    Constant(SubqueryId),
    /// Its result takes the place of this query.
    Query(usize),
    /// If there are few rows, these filter others.
    Attempt(Attempt),
    /// These are all rounds that are left of a recursion, which is this query.
    Rounds(usize),
    /// Whether there are any rows, see [`Check`].
    Check,
}

/// Rules can only change so much. If they need more rounds than this, two of them undo each other's work.
const MOST_ROUNDS: usize = 20;

impl<'a> Planner<'a> {
    /// `sources` are the tables of the statement.
    pub fn new(front_end: &'a FrontEnd<'a>, sources: Vec<Source>, options: &'a OptimizerOptions) -> Result<Self> {
        let slow_tables = sources.iter().enumerate().filter(|(_, source)| source.is_slow).map(|(number, _)| number).collect();
        let joins_lists = options.without.contains(&Optimization::ListFunctions);
        let known = Known { all_failed: options.only_outer_values, joins_lists, slow_tables, large_intervals: options.only_large_intervals, ..Known::default() };
        let program = Program { queries: vec![], root: 0, first: vec![], has_intervals: false };
        let mut planner = Planner {
            front_end,
            options,
            sources,
            known,
            is_outdated: false,
            program,
            states: vec![],
            sides: 0,
            running: HashMap::new(),
            parts: 0,
            results: HashMap::new(),
            named: HashMap::new(),
            large: vec![],
            failure: None,
            check: None,
            has_endless: false,
            decisions: vec![],
            labels: HashMap::new(),
            names_of_parts: HashMap::new(),
            steps: HashMap::new(),
        };
        planner.start()?;
        Ok(planner)
    }

    /// Makes a new program with everything that's known by now.
    fn start(&mut self) -> Result<()> {
        (self.is_outdated, self.failure) = (false, None);
        self.program = (self.front_end)(&self.known).map_err(|error| self.reason(error))?;
        self.states = self.program.queries.iter().map(|query| State::new(query.named.and_then(|named| self.named.get(&named)).map(|result| result.part))).collect();
        self.sides = self.count_sides();
        self.store_unrepeatable();
        self.enlarge_inputs()
    }

    /// How often everything that's left reads a table of the statement, by its number.
    pub fn count_reads(&self, table: usize) -> usize {
        self.order().into_iter().map(|query| self.program.queries[query].plan.count_reads(table)).sum()
    }

    /// The next part. `None` if everything that's left has to wait for parts that are still running.
    pub fn next(&mut self) -> Result<Option<Part>> {
        loop {
            self.optimize();
            let mut ready = self.program.first.iter().filter(|first| self.is_complete(first.query)).copied().peekable();
            if ready.peek().is_none() && self.is_outdated && self.running.is_empty() {
                self.start()?;
                continue;
            }
            let found = match ready.peek() {
                _ if let Some(check) = &self.check => self.find_check(check),
                Some(_) => ready.find_map(|First { query, subquery, wanted }| self.find(query, For::Constant(subquery), Then::Constant(wanted, self.program.queries[query].result()[0].1), None, &RefCell::default())),
                None if self.is_outdated => None,
                None => self.find(self.program.root, For::Result, Then::Return(self.program.queries[self.program.root].result()), None, &RefCell::default()),
            };
            let Some((mut part, running)) = found else {
                self.take_failure()?;
                if self.avoid_endless()? {
                    continue;
                }
                return Ok(None);
            };
            if let For::Result | For::Query(_) | For::Constant(_) = running.of && self.query_of(&running.of).is_some_and(|query| self.group_first(query) || self.group_there(query) || self.sort_there(query) || self.split_uuids(query) || self.calculate_late(query) || self.read_best_rows_later(query) || self.read_late(query) || self.count_with_sketches(query) || self.enlarge_decimals(query)) {
                continue;
            }
            // Whether that can lead to something better is only known by now.
            if let For::Result | For::Query(_) | For::Constant(_) = running.of && let Some(query) = self.query_of(&running.of) {
                part.counts_pairs = self.counts_pairs(query);
                part.filter = self.added_filter(query);
                part.large = self.states[query].large.as_ref().map(|large| large.query.clone());
                if let (Some(large), Then::Store { unless: Some(most), .. }) = (&mut part.large, &part.then) {
                    large.plan = large.plan.clone().with_at_most(*most);
                }
            }
            #[cfg(debug_assertions)]
            part.plan.check().unwrap_or_else(|reason| panic!("part {} has a plan that nothing expects: {reason:.300}, in {}", part.number, self.describe(&part.plan)));
            part.names = self.names_of_tables(&part.plan);
            if self.options.takes_notes {
                self.remember_names(part.number, &running.of);
                self.remember_label(part.number, &running.of);
                part.sides = self.sides_of_tables(&part.plan);
                part.description = Some(self.description(&part.plan, &running.of, &part.then));
            }
            self.running.insert(part.number, running);
            self.parts += 1;
            self.forget_results();
            return Ok(Some(part));
        }
    }

    /// Finds something that can run, so that this query can run later. If nothing else has to run before, that's the query itself. `seen` has the queries that this was
    /// tried for already, in vain. Many can read the same one, and trying it again for each of them would take far too long if that happens on several levels.
    fn find(&self, number: usize, of: For, then: Then, can_fail: Option<SubqueryId>, seen: &RefCell<HashSet<usize>>) -> Option<(Part, Running)> {
        if !seen.borrow_mut().insert(number) {
            return None;
        }
        let query = &self.program.queries[number];
        // If this one fails, that can be because something within it did, which may have another way to run.
        let can_fail = query.can_fail_without_reason.or(can_fail);
        if self.is_waiting(number) {
            return None;
        }
        if self.recursion(number).is_some() {
            return self.find_round(number, can_fail, seen);
        }
        let inner = |inner: usize| self.find(inner, For::Query(inner), self.store(inner), can_fail, seen);
        if let Some(outer) = self.outer_first(number) {
            return inner(outer);
        }
        match self.attempt(number) {
            Some(narrow::First::Attempt(attempt)) => {
                let Attempt { plan, columns, types, most, .. } = &attempt;
                let then = Then::Store { types: types.clone(), columns: columns.clone(), unless: *most, adds_to: None, grows: false };
                let part = Part { number: self.parts, plan: plan.clone(), names: vec![], sides: vec![], description: None, first_of_each: None, is_repeated: false, numbered: None, enough: None, counts_pairs: false, filter: None, large: None, then };
                return Some((part, Running { columns: columns.clone(), of: For::Attempt(attempt), can_fail, rows: 0 }));
            }
            Some(narrow::First::Query(query)) => return inner(query),
            None => {}
        }
        let mut before = query.plan.queries();
        if !before.is_empty() {
            if let Some(early) = self.early(number) {
                // A recursion may never end, so everything else comes first.
                before.retain(|inner| self.recursion(*inner).is_none());
                if before.is_empty() {
                    return self.find_early(number, early, of, then, can_fail, seen);
                }
            }
            before.sort_by_key(|inner| (self.can_be_filtered(number, *inner), self.likely_rows(*inner)));
            return before.into_iter().find_map(inner);
        }
        let Query { mut plan, first_of_each, is_repeated, numbered, outputs: columns, .. } = query.clone();
        if let Then::Store { unless: Some(most), .. } = then {
            plan = plan.with_at_most(most);
        }
        Some((Part { number: self.parts, plan, names: vec![], sides: vec![], description: None, first_of_each, is_repeated, numbered, enough: None, counts_pairs: false, filter: None, large: None, then }, Running { of, columns, can_fail, rows: 0 }))
    }

    /// Whether something that runs right now has to be finished before anything else can be done for a query.
    fn is_waiting(&self, number: usize) -> bool {
        self.running.values().any(|running| self.query_of(&running.of) == Some(number))
    }

    /// The query that something runs for. `None` if there's a new program since then.
    fn query_of(&self, of: &For) -> Option<usize> {
        match of {
            For::Query(query) => Some(*query),
            For::Attempt(attempt) => Some(attempt.reader),
            For::Rounds(recursion) => Some(*recursion),
            For::Check => None,
            For::Constant(subquery) => self.program.first.iter().find(|first| first.subquery == *subquery).map(|first| first.query),
            For::Result => Some(self.program.root),
        }
    }

    /// Whether a query has to stay as it is: because it runs already, because a later program could need all of its rows, because there may be a result
    /// for it, or because it's a recursion.
    fn is_fixed(&self, number: usize) -> bool {
        self.recursion(number).is_some() || matches!(self.program.queries[number].named, Some(Named::Table(_))) || self.states[number].before.is_some() || self.is_waiting(number)
    }

    fn store(&self, number: usize) -> Then {
        let query = &self.program.queries[number];
        let unless = self.states[number].most.map(|most| most.saturating_add(1));
        Then::Store { types: query.all_columns().iter().map(|column| column.ty).collect(), columns: query.outputs.clone(), unless, adds_to: None, grows: false }
    }

    /// Has to be told for every part that is done.
    pub fn finished(&mut self, part: usize, outcome: Outcome) {
        let Running { of, columns, rows, .. } = self.running.remove(&part).expect("it was running");
        match (of, outcome) {
            (of, Outcome::TooFew) => {
                self.gave_up(GaveUp::TooFewRows(rows), "run again with more");
                if let Some(query) = self.query_of(&of) {
                    self.states[query].tried = rows;
                }
            }
            (of, Outcome::ManyPairs(pairs)) => {
                self.gave_up(GaveUp::ManyPairs, "plan again");
                if let Some(query) = self.query_of(&of) {
                    self.states[query].pairs = Some(pairs);
                }
            }
            (of, Outcome::InVain) => {
                self.gave_up(GaveUp::SlowFilter, "run again without it");
                self.leave_out_filter(self.query_of(&of).expect("the program hasn't changed"));
            }
            (For::Constant(subquery), Outcome::Constant(value)) => {
                self.known.values.insert(subquery, value.for_front_end());
                self.program.first.retain(|first| first.subquery != subquery);
                self.is_outdated = true;
            }
            (For::Rounds(recursion), Outcome::Repeated) => self.finish_recursion(recursion),
            (For::Rounds(recursion), Outcome::NotAtOnce) => {
                self.gave_up(GaveUp::RoundsAtOnce, "run one by one");
                self.states[recursion].has_single_rounds = true;
            }
            (For::Rounds(_), Outcome::Unneeded) => {}
            (For::Check, Outcome::Stored(stored)) => self.finish_check(stored.facts.most_rows > 0),
            (For::Query(query), Outcome::Stored(mut stored)) => {
                let all = stored.all.take();
                self.has_groups(query);
                self.results.insert(part, Finished { stored, columns, unique: self.unique_columns(query) });
                self.finish_query(query, part);
                self.finish_round(query, part, all);
            }
            (For::Attempt(attempt), Outcome::Stored(stored)) => {
                self.results.insert(part, Finished { stored, columns, unique: vec![] });
                self.succeeded(attempt, part);
            }
            (For::Query(query), Outcome::TooMany) if self.states[query].groups_for.is_some() => {
                self.gave_up(GaveUp::TooManyGroups, "join without grouping first");
                self.join_as_before(query);
            }
            (For::Query(query), Outcome::TooMany) => {
                self.gave_up(GaveUp::TooManyRows, "join directly");
                self.join_with_others(query);
            }
            (For::Attempt(attempt), Outcome::TooMany) => {
                self.gave_up(GaveUp::TooManyRows, None);
                self.large.extend(attempt.plan.rows_and_limit().map(|(rows, limit)| (rows.clone(), limit)));
            }
            _ => unreachable!("parts say what should happen with their rows"),
        }
    }

    /// Gives up a query that has only run on its own as an attempt. Then rules make it a part of the one that reads it again.
    fn join_with_others(&mut self, query: usize) {
        let state = &mut self.states[query];
        (state.most, state.is_separate) = (None, false);
        if std::mem::take(&mut state.compares_pairs) {
            for reader in self.order() {
                self.states[reader].compares_together |= self.program.queries[reader].plan.queries().contains(&query);
            }
        }
    }

    /// The result of a query takes its place.
    fn finish_query(&mut self, query: usize, part: usize) {
        let (state, is_shared) = (&self.states[query], self.uses(query) > 1);
        let is_worth_it = |named: &Named| matches!(named, Named::Table(_)) || is_shared && state.narrowed_by.is_empty();
        if let Some(named) = self.program.queries[query].named.filter(is_worth_it) {
            self.named.insert(named, Reusable { part, rows: state.passed.clone() });
        }
        self.replace(query, part);
    }

    /// The same for one that has failed. If there's no other way, the statement fails as well.
    pub fn failed(&mut self, part: usize, error: Error) -> Result<()> {
        let Running { of, can_fail, .. } = self.running.remove(&part).expect("it was running");
        let error = self.reason(error);
        match of {
            For::Rounds(number) if matches!(error, Error::Endless) => {
                self.states[number].is_endless = true;
                return Ok(());
            }
            // The recursion is still the reason if there's no other way.
            For::Check => {
                self.finish_check(true);
                return Ok(());
            }
            // Its value needs another one that has no end.
            For::Constant(subquery) if matches!(error, Error::Endless) && let Some(first) = self.program.first.iter().find(|first| first.subquery == subquery).copied() => {
                self.fail_where_needed(first);
                return Ok(());
            }
            _ => {}
        }
        if let Error::SumOverflow | Error::OutOfRange = error && self.program.has_intervals && !self.known.large_intervals {
            self.gave_up(GaveUp::Failed(error), "run again with large intervals");
            self.known.large_intervals = true;
            // Results so far may have other types.
            self.named.retain(|named, _| matches!(named, Named::Table(_)));
            self.program.first.clear();
            self.is_outdated = true;
            return Ok(());
        }
        let is_about_values = error.is_about_row() || matches!(error, Error::SeveralRows | Error::SumOverflow);
        if is_about_values && let Some(query) = self.query_of(&of) && self.join_without_groups(query) {
            self.gave_up(GaveUp::Failed(error), "run again without grouping before joins");
            return Ok(());
        }
        if let For::Query(query) = of && self.states[query].most.is_some() && is_about_values {
            // That could be about a row that nobody needs once it's joined with the others.
            self.gave_up(GaveUp::Failed(error), "join directly");
            self.join_with_others(query);
            return Ok(());
        }
        let Some(subquery) = can_fail.filter(|_| is_about_values) else {
            if !matches!(of, For::Rounds(_)) && self.query_of(&of).is_none_or(|query| !self.is_of_round(query)) {
                return Err(error);
            }
            self.failure = Some(error.clone());
            self.gave_up(GaveUp::Failed(error), "earlier rounds may be enough");
            return Ok(());
        };
        self.gave_up(GaveUp::Failed(error), "run again for fewer rows");
        self.run_where_needed(subquery);
        Ok(())
    }

    /// Whether there's a way for a part that could need less memory. `has_disk` says whether sorted rows can go there.
    pub fn can_need_less_memory(&self, part: usize, has_disk: bool) -> bool {
        let of = &self.running[&part].of;
        let sorts = |query: usize| has_disk && !matches!(of, For::Attempt(_) | For::Rounds(_)) && self.program.queries[query].plan.clone().sort_by_place();
        self.query_of(of).is_some_and(|query| self.with_groups(query).is_some() || sorts(query))
    }

    /// If it needed too much, that's how it runs then.
    pub fn needs_less_memory(&mut self, part: usize) {
        let query = self.query_of(&self.running[&part].of).expect("there's another way for it");
        self.running.remove(&part);
        if self.join_without_groups(query) {
            self.gave_up(GaveUp::Memory, "run again without grouping before joins");
        } else {
            self.program.queries[query].plan.sort_by_place();
            self.gave_up(GaveUp::Memory, "run again and sort by row number");
        }
    }

    /// Runs a subquery again, only for the rows for which the query around it needs a value.
    fn run_where_needed(&mut self, subquery: SubqueryId) {
        self.known.failed.insert(subquery);
        self.program.first.clear();
        self.is_outdated = true;
    }

    /// Why something failed. Values that have no end fail like any calculation.
    fn reason(&self, error: Error) -> Error {
        if self.has_endless && error.is_about_row() { Error::Endless } else { error }
    }

    /// Whether anything that's left can read the result of a part.
    pub fn is_needed(&self, part: usize) -> bool {
        self.results.contains_key(&part)
    }

    /// Forgets the results that nothing can read anymore.
    fn forget_results(&mut self) {
        if self.program.first.is_empty() && !self.is_outdated {
            // There won't be another program, unless something fails. Then these run again, if that's possible.
            self.named.retain(|named, _| matches!(named, Named::Table(_)));
        }
        let queries = self.order().into_iter().map(|query| &self.program.queries[query].plan);
        let mut needed: HashSet<usize> = queries.flat_map(|plan| plan.tables()).flat_map(|(origin, _)| origin.stored()).collect();
        needed.extend(self.named.values().map(|result| result.part));
        let before = self.states.iter().flat_map(|state| state.before_groups.iter().chain(state.groups_for.iter().map(|(_, before, _)| before)));
        needed.extend(before.flat_map(|before| before.results()));
        needed.extend(self.states.iter().filter_map(|state| if let Some(combined::Length::Sampled(part)) = state.length_of_periods { Some(part) } else { None }));
        self.results.retain(|part, _| needed.contains(part));
        let is_there = |plan: &Plan| plan.tables().iter().flat_map(|(origin, _)| origin.stored()).all(|part| self.results.contains_key(&part));
        self.large.retain(|(plan, _)| is_there(plan));
    }

    /// Whether everything is known for a query, and for all others that it needs.
    fn is_complete(&self, number: usize) -> bool {
        self.are_complete(number, &mut HashSet::new())
    }

    /// Queries that were seen already don't have to be checked once more.
    fn are_complete(&self, number: usize, seen: &mut HashSet<usize>) -> bool {
        if !seen.insert(number) {
            return true;
        }
        let is_known = |expr: &Expr| expr.find(|part| part.kind == ExprKind::Unknown).is_empty();
        let mut is_there = |(origin, _): &(&Origin, &Facts)| match origin {
            Origin::Constants(rows) => rows.columns.iter().flatten().all(is_known),
            origin => origin.queries().into_iter().all(|query| self.are_complete(query, seen)) && origin.exprs().into_iter().all(is_known),
        };
        let plan = &self.program.queries[number].plan;
        plan.exprs().into_iter().all(is_known) && plan.tables().iter().all(&mut is_there)
    }
}

impl Planner<'_> {
    /// Changes the program until no rule can make it better.
    fn optimize(&mut self) {
        for round in 0.. {
            debug_assert!(round < MOST_ROUNDS, "the rules don't come to an end: {:?}", self.program);
            let is_better = self.go_up() | self.go_down() || self.reuse_results();
            if !is_better || round == MOST_ROUNDS {
                break;
            }
        }
        #[cfg(debug_assertions)]
        self.check();
    }

    /// Every query has to return what the others read. Otherwise, they'd read memory that isn't there. And its plan needs the form that all rules expect.
    #[cfg(debug_assertions)]
    fn check(&self) {
        for number in self.order() {
            let plan = &self.program.queries[number].plan;
            plan.check().unwrap_or_else(|reason| panic!("query {number} has a plan that nothing expects: {reason:.300}, in {}", self.describe(plan)));
            for needs::NeedsOfTable { origin, columns, .. } in plan.needs_of_tables(vec![vec![]; plan.tables().len()]) {
                let there = match origin {
                    Origin::Query(query) => &self.program.queries[*query].outputs,
                    Origin::Stored(part) => &self.results[part].columns,
                    _ => continue,
                };
                assert!(columns.iter().all(|column| there.contains(column)), "{columns:?} of {origin:?}, which only has {there:?}, for {plan:?}");
            }
        }
    }

    /// Uses the results that were there before the program, if they have everything that's needed. Returns whether there were any.
    fn reuse_results(&mut self) -> bool {
        let queries: Vec<(usize, usize)> = self.order().into_iter().filter_map(|query| Some((query, self.states[query].before.take()?))).collect();
        for (query, part) in &queries {
            let (needs, columns) = (&self.states[*query].needs, &self.results[part].columns);
            let result = self.named.values().find(|result| result.part == *part).expect("it's from there");
            let has_all = needs.columns.iter().all(|column| columns.contains(column)) && result.rows.include(&needs.rows);
            if has_all && self.take_types_of(*query, *part) {
                self.decided(|planner| Decision::Reused { result: planner.name_of(&Origin::Stored(*part)), query: planner.name_of_query(*query) });
                self.replace(*query, *part);
            }
        }
        !queries.is_empty()
    }

    /// The numbers of all queries that something needs, each one after those that it reads.
    fn order(&self) -> Vec<usize> {
        self.order_of(self.targets())
    }

    /// The same for those that one of these queries needs, including itself.
    fn order_of(&self, targets: impl IntoIterator<Item = usize>) -> Vec<usize> {
        fn add(program: &Program, number: usize, all: &mut Vec<usize>, seen: &mut [bool]) {
            if !std::mem::replace(&mut seen[number], true) {
                program.queries[number].plan.queries().into_iter().for_each(|inner| add(program, inner, all, seen));
                all.push(number);
            }
        }
        let (mut all, mut seen) = (vec![], vec![false; self.program.queries.len()]);
        targets.into_iter().for_each(|number| add(&self.program, number, &mut all, &mut seen));
        all
    }

    /// The queries whose results aren't just for others.
    fn targets(&self) -> impl Iterator<Item = usize> {
        self.program.first.iter().map(|first| first.query).chain([self.program.root]).chain(self.check.as_ref().map(Check::query))
    }

    /// Runs the rules that go by what a query reads.
    fn go_up(&mut self) -> bool {
        let mut is_better = false;
        for number in self.order() {
            is_better |= self.apply(rules::UP, number) || self.start_round(number);
        }
        is_better
    }

    /// Finds out what's needed of each query, and runs the rules that go by that.
    fn go_down(&mut self) -> bool {
        self.states.iter_mut().for_each(|state| state.needs = Needs::default());
        for number in self.targets().collect::<Vec<_>>() {
            self.states[number].needs.add((0..self.program.queries[number].names.len()).collect(), vec![], true);
        }
        let mut left = self.order();
        let mut known: HashSet<usize> = left.iter().copied().collect();
        let mut is_better = false;
        while let Some(number) = left.pop() {
            is_better |= self.apply(rules::DOWN, number);
            // If it reads others by now, nothing else does.
            left.extend(self.program.queries[number].plan.queries().into_iter().filter(|inner| known.insert(*inner)));
            for (inner, columns, conditions, duplicates) in self.needs_of_inputs(number) {
                self.states[inner].needs.add(columns, conditions, duplicates);
            }
        }
        is_better
    }

    fn apply(&mut self, rules: &[rules::Rule], number: usize) -> bool {
        let is_on = |rule: &&rules::Rule| rule.of.is_none_or(|optimization| !self.options.without.contains(&optimization));
        if self.is_fixed(number) {
            return false;
        }
        let mut is_better = false;
        for rule in rules.iter().filter(is_on) {
            if (rule.apply)(self, number) {
                is_better = true;
                self.changed(rule.of.map_or("splitting joins".into(), |of| of.to_string()), number);
            }
        }
        is_better
    }

    /// How often the result of a query is read.
    fn uses(&self, number: usize) -> usize {
        self.order().into_iter().flat_map(|query| self.program.queries[query].plan.queries()).filter(|query| *query == number).count()
    }

    fn add(&mut self, query: Query) -> usize {
        self.program.queries.push(query);
        self.states.push(State::new(None));
        self.program.queries.len() - 1
    }

    fn set_plan(&mut self, number: usize, plan: Plan) {
        self.program.queries[number].plan = plan;
        self.states[number].connections = None;
    }

    /// From now on, whoever reads the result of a query gets a stored one.
    fn replace(&mut self, query: usize, result: usize) {
        let Finished { stored: Stored { facts, .. }, columns, .. } = &self.results[&result];
        for (reader, state) in self.program.queries.iter_mut().zip(&mut self.states) {
            let mut change = |origin: &mut Origin, known: &mut Facts| {
                if *origin == Origin::Query(query) {
                    *origin = Origin::Stored(result);
                    become_exact(known, facts, columns);
                    // These rely on what was known about it.
                    state.connections = None;
                }
            };
            reader.plan.tables_mut().into_iter().for_each(|(origin, facts)| origin.for_each(facts, &mut change));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{Column, Schema, Statement, Zone};

    /// What becomes of a statement before anything has run. `schema_of` looks up a table by name.
    pub fn optimized(sql: &str, schema_of: impl FnMut(&str) -> Schema) -> Program {
        let statement = Statement::new(sql, Zone::utc(), &[]).unwrap();
        let schemas: Vec<Schema> = statement.tables().iter().map(|name| &name[..]).map(schema_of).collect();
        let (front_end, options) = (|known: &Known| statement.program(&schemas, known), OptimizerOptions::default());
        let mut planner = Planner::new(&front_end, vec![Source::default(); schemas.len()], &options).unwrap();
        planner.optimize();
        planner.program
    }

    /// The same if all tables have the numbers `k` and `x`.
    pub fn program(sql: &str) -> Program {
        optimized(sql, |_| Schema::new(["k", "x"], Facts::exact(100, vec![Column::any(Type::Int64, true); 2])))
    }

    /// All parts of such a statement, one after the other. All results have ten rows, which are too many to filter anything with them.
    pub fn parts(sql: &str, source: Source) -> Vec<String> {
        parts_of(&[sql], source)
    }

    /// The same as plans.
    pub fn plans(sql: &str, source: Source) -> Vec<Plan> {
        plans_of(&[sql], source)
    }

    /// The same if there's another statement from the first constant on. Both have to be over the same tables.
    fn parts_of(statements: &[&str], source: Source) -> Vec<String> {
        plans_of(statements, source).iter().map(plan_shape).collect()
    }

    fn plans_of(statements: &[&str], source: Source) -> Vec<Plan> {
        let statements: Vec<Statement> = statements.iter().map(|sql| Statement::new(sql, Zone::utc(), &[]).unwrap()).collect();
        let schema = Schema::new(["k", "x"], Facts::exact(100, vec![Column::any(Type::Int64, true); 2]));
        let schemas = vec![schema; statements[0].tables().len()];
        let front_end = |known: &Known| statements[if known.values.is_empty() { 0 } else { statements.len() - 1 }].program(&schemas, known);
        let options = OptimizerOptions::default();
        let mut planner = Planner::new(&front_end, vec![source; schemas.len()], &options).unwrap();
        let mut all = vec![];
        loop {
            let Part { number, plan, then, .. } = planner.next().unwrap().unwrap();
            all.push(plan);
            let outcome = match then {
                Then::Return(_) => return all,
                Then::Constant(_, ty) => Outcome::Constant(Expr::constant(7, ty)),
                Then::Store { unless: Some(_), .. } => Outcome::TooMany,
                Then::Store { types, .. } => {
                    let facts = Facts::exact(10, types.iter().map(|ty| Column::any(*ty, true)).collect());
                    Outcome::Stored(Stored { facts, row: None, all: None })
                }
                Then::Repeat { .. } => Outcome::Repeated,
            };
            planner.finished(number, outcome);
        }
    }

    /// The operators of a query, from its tables on. `Query` is the result of another one.
    pub fn shape(program: &Program, number: usize) -> String {
        plan_shape(&program.queries[number].plan)
    }

    pub fn plan_shape(plan: &Plan) -> String {
        let start = match plan.source() {
            Plan::Scan { origin: Origin::Query(_), .. } => "Query",
            Plan::Scan { origin: Origin::Stored(_), .. } => "Stored",
            Plan::Scan { .. } => "Scan",
            _ => "Join",
        };
        let name = |operator: &&Plan| format!("{operator:?}").split(' ').next().unwrap().to_string();
        [start.to_string()].into_iter().chain(plan.operators().iter().map(name)).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn results_are_used_again() {
        // The constant needs it first. After that, there's a new program.
        let parts = |select: &str| {
            let with = "WITH w AS (SELECT k, count(*) AS n, max(x) AS m FROM a GROUP BY k)";
            parts(&format!("{with} SELECT {select} FROM w AS p LEFT JOIN (SELECT k, avg(n) AS n FROM w GROUP BY k) AS q ON p.k = q.k WHERE p.n > (SELECT avg(n) FROM w)"), Source::default())
        };
        let all = ["Scan Aggregate Project", "Stored Aggregate Limit Project", "Stored Aggregate Project", "Join Project"];
        assert_eq!(parts("p.k, q.n"), all);
        // Here, the program starts with all columns, but nobody needs the last one.
        assert_eq!(parts("q.n, (SELECT count(*) FROM b WHERE b.x = p.k AND b.k IN (SELECT k FROM c WHERE c.x = p.n))")[..4], all);
    }

    /// A result only has the rows and columns that its readers needed at that time. Later, there can be others.
    #[test]
    fn results_that_miss_something_are_not_used_again() {
        let with = |select: &str| format!("WITH w AS (SELECT k, count(*) AS n, max(x) AS m FROM a GROUP BY k) {select}");
        let first = with("SELECT k FROM w WHERE k = 1 AND n > (SELECT max(n) FROM w WHERE k = 1)");
        let then = |select: &str| parts_of(&[&first, &with(select)], Source::default())[2..].to_vec();
        // Each reader still checks its own conditions.
        assert_eq!(then("SELECT k, n FROM w WHERE k = 1"), ["Stored Filter Project"]);
        assert_eq!(then("SELECT k, n FROM w WHERE k = 1 AND n > 5"), ["Stored Filter Project"]);
        // Other rows, and another column.
        assert_eq!(then("SELECT k, n FROM w"), ["Scan Aggregate Project"]);
        assert_eq!(then("SELECT k, n FROM w WHERE k = 1 OR k = 2"), ["Scan Filter Aggregate Project"]);
        assert_eq!(then("SELECT k, m FROM w WHERE k = 1"), ["Scan Filter Aggregate Project"]);
    }

    /// Several parts can run at once, but not before what they need.
    #[test]
    fn parts_wait_for_each_other() {
        let statement = Statement::new("SELECT k FROM a WHERE x > (SELECT avg(x) FROM b WHERE x > (SELECT avg(x) FROM c)) AND k < (SELECT max(k) FROM d)", Zone::utc(), &[]).unwrap();
        let schemas = vec![Schema::new(["k", "x"], Facts::exact(100, vec![Column::any(Type::Int64, true); 2])); 4];
        let (front_end, options) = (|known: &Known| statement.program(&schemas, known), OptimizerOptions::default());
        let mut planner = Planner::new(&front_end, vec![Source::default(); 4], &options).unwrap();
        let mut running: Vec<usize> = std::iter::from_fn(|| planner.next().unwrap()).map(|part| part.number).collect();
        // The one over `b` needs a constant, and so does the result.
        assert_eq!(running.len(), 2);
        let constant = || Outcome::Constant(Expr::constant(7, Type::Int64));
        planner.finished(running.remove(0), constant());
        planner.finished(running.remove(0), constant());
        let next = planner.next().unwrap().unwrap();
        assert!(matches!(next.then, Then::Constant(..)) && planner.next().unwrap().is_none());
        planner.finished(next.number, constant());
        assert!(matches!(planner.next().unwrap().unwrap().then, Then::Return(_)));
    }

    /// Each query reads the one before it twice, so there are 2^40 ways through all of them. Planning has to look at each one only once, or this takes forever.
    #[test]
    fn results_that_are_read_twice_on_many_levels() {
        const LEVELS: usize = 40;
        let schemas = [Schema::new(["k", "x"], Facts::exact(100, vec![Column::any(Type::Int64, true); 2]))];
        let query = |sql: &str| {
            let mut program = Statement::new(sql, Zone::utc(), &[]).unwrap().program(&schemas, &Known::default()).unwrap();
            program.queries.swap_remove(program.root)
        };
        let mut queries = vec![query("SELECT k, max(x) AS x FROM a WHERE x > 5 GROUP BY k")];
        for level in 1..=LEVELS {
            let mut next = query("SELECT p.k, max(q.x) AS x FROM a AS p JOIN a AS q ON p.k = q.k WHERE q.x > 5 GROUP BY p.k");
            next.plan.tables_mut().into_iter().for_each(|(origin, facts)| (*origin, *facts) = (Origin::Query(level - 1), Facts::unknown([Type::Int64; 2])));
            queries.push(next);
        }
        let front_end = |_: &Known| Ok(Program { queries: queries.clone(), root: LEVELS, first: vec![], has_intervals: false });
        let options = OptimizerOptions::default();
        let mut planner = Planner::new(&front_end, vec![Source::default()], &options).unwrap();
        for level in 0..=LEVELS {
            let Part { number, then, .. } = planner.next().unwrap().unwrap();
            assert_eq!(matches!(then, Then::Return(_)), level == LEVELS);
            if let Then::Store { types, .. } = then {
                let facts = Facts::exact(10, types.iter().map(|ty| Column::any(*ty, true)).collect());
                planner.finished(number, Outcome::Stored(Stored { facts, row: None, all: None }));
            }
        }
    }

    #[test]
    fn tables_that_can_only_be_read_once() {
        let once = |sql: &str| parts(sql, Source { is_repeatable: false, ..Source::default() });
        assert_eq!(once("SELECT k, sum(x) FROM a WHERE x > 5 GROUP BY k"), ["Scan Filter Aggregate Project"]);
        assert_eq!(once("SELECT count(*) FROM a JOIN b ON a.k = b.k"), ["Scan Project", "Scan Project", "Join Aggregate Project"]);
        assert_eq!(once("SELECT k FROM a WHERE x > (SELECT avg(x) FROM a)"), ["Scan Project", "Stored Aggregate Limit Project", "Stored Filter Project"]);
        assert_eq!(once("SELECT k FROM a WHERE x > 5 UNION ALL SELECT x FROM a WHERE k < 3"), ["Scan Project", "Scan Project"]);
    }
}
