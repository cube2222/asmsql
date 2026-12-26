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

mod columns;
mod conditions;
pub mod extremes;
pub mod joins;
mod merge;
mod narrow;
mod needs;
mod rules;
mod sides;
mod single;
mod source;

pub use rules::Optimization;
pub use source::Source;

use crate::{Error, Expr, ExprKind, Facts, First, FirstOfEach, Known, Named, Origin, Plan, Program, Query, Result, SubqueryId, Type, Wanted};
use joins::Connections;
use narrow::Attempt;
use needs::Needs;
use std::collections::{BTreeSet, HashMap, HashSet};

/// Makes a program, given what's known about the subqueries of a statement.
pub type FrontEnd<'a> = dyn Fn(&Known) -> Result<Program> + 'a;

/// How statements are optimized. Anything but the default is only for tests.
#[derive(Clone, Debug, Default)]
pub struct OptimizerOptions {
    pub filters: SubqueryFilters,
    /// Whether subqueries that depend on the query around them always run for just the values that the outer rows have, instead of all of their
    /// own keys.
    pub only_outer_values: bool,
    /// What it does without.
    pub without: BTreeSet<Optimization>,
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

/// Something that can run now, because all that it reads is there.
#[derive(Debug)]
pub struct Part {
    /// Tells it apart from all others of the statement. If its result is stored, that's what it's called in [`Origin::Stored`].
    pub number: usize,
    pub plan: Plan,
    /// See [`Query`].
    pub first_of_each: Option<FirstOfEach>,
    pub is_repeated: bool,
    pub then: Then,
}

/// What happens with the rows of a part.
#[derive(Debug)]
pub enum Then {
    /// They are the result of the statement. These are the names of the columns.
    Return(Vec<String>),
    /// They become a table with columns of these types. The plan only makes some of them, which have these numbers. If there are as many rows as
    /// in `unless`, nobody needs it.
    Store { types: Vec<Type>, columns: Vec<usize>, unless: Option<usize> },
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
    Constant(Expr),
}

/// What's known about a result that is stored.
#[derive(Clone, Debug)]
pub struct Stored {
    pub facts: Facts,
    /// If it's a single row, its values. Only if these can be used as constants.
    pub row: Option<Vec<Expr>>,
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
    /// The parts that aren't done yet.
    running: HashMap<usize, Running>,
    /// How many parts there were so far.
    parts: usize,
    /// The results that are stored, each with the numbers of the columns that it has.
    results: HashMap<usize, (Stored, Vec<usize>)>,
    /// The results that have all rows, and that another program can use as well.
    named: HashMap<Named, usize>,
    /// What turned out to have too many rows to filter anything with them.
    large: Vec<Plan>,
}

/// What's known about a query, apart from the query itself.
#[derive(Default)]
struct State {
    needs: Needs,
    /// How its tables are connected, if it has a join. `None` if that isn't known yet.
    connections: Option<Connections>,
    /// The conditions that all rows of its result pass, because nobody needs the others.
    passed: Vec<Expr>,
    /// The stored results in which all of its rows have a match, for the same reason.
    narrowed_by: Vec<usize>,
}

struct Running {
    of: For,
    /// The columns that it makes.
    columns: Vec<usize>,
    /// The subquery that has to run in another way if this fails.
    can_fail: Option<SubqueryId>,
}

/// Why a part runs.
enum For {
    Result,
    Constant(SubqueryId),
    /// Its result takes the place of this query.
    Query(usize),
    /// If there are few rows, these filter others.
    Attempt(Attempt),
}

/// Rules can only change so much. If they need more rounds than this, two of them undo each other's work.
const MOST_ROUNDS: usize = 20;

impl<'a> Planner<'a> {
    /// `sources` are the tables of the statement.
    pub fn new(front_end: &'a FrontEnd<'a>, sources: Vec<Source>, options: &'a OptimizerOptions) -> Result<Self> {
        let slow_tables = sources.iter().enumerate().filter(|(_, source)| source.is_slow).map(|(number, _)| number).collect();
        let known = Known { all_failed: options.only_outer_values, slow_tables, ..Known::default() };
        let program = Program { queries: vec![], root: 0, first: vec![] };
        let mut planner = Planner {
            front_end,
            options,
            sources,
            known,
            is_outdated: false,
            program,
            states: vec![],
            running: HashMap::new(),
            parts: 0,
            results: HashMap::new(),
            named: HashMap::new(),
            large: vec![],
        };
        planner.start()?;
        Ok(planner)
    }

    /// Makes a new program with everything that's known by now.
    fn start(&mut self) -> Result<()> {
        self.is_outdated = false;
        self.program = (self.front_end)(&self.known)?;
        self.states = self.program.queries.iter().map(|_| State::default()).collect();
        self.store_unrepeatable();
        self.go_down(rules::FIRST);
        Ok(())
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
                Some(_) => ready.find_map(|First { query, subquery, wanted }| self.find(query, For::Constant(subquery), Then::Constant(wanted, self.program.queries[query].types()[0]), None)),
                None if self.is_outdated => None,
                None => self.find(self.program.root, For::Result, Then::Return(self.program.queries[self.program.root].names.clone()), None),
            };
            let Some((part, running)) = found else { return Ok(None) };
            self.running.insert(part.number, running);
            self.parts += 1;
            self.forget_results();
            return Ok(Some(part));
        }
    }

    /// Finds something that can run, so that this query can run later. If nothing else has to run before, that's the query itself.
    fn find(&self, number: usize, of: For, then: Then, can_fail: Option<SubqueryId>) -> Option<(Part, Running)> {
        let query = &self.program.queries[number];
        // If this one fails, that can be because something within it did, which may have another way to run.
        let can_fail = query.can_fail_without_reason.or(can_fail);
        if self.is_waiting(number) {
            return None;
        }
        let inner = |inner: usize| self.find(inner, For::Query(inner), self.store(inner), can_fail);
        match self.attempt(number) {
            Some(narrow::First::Attempt(attempt)) => {
                let Attempt { plan, columns, types, most, .. } = &attempt;
                let then = Then::Store { types: types.clone(), columns: columns.clone(), unless: *most };
                let part = Part { number: self.parts, plan: plan.clone(), first_of_each: None, is_repeated: false, then };
                return Some((part, Running { columns: columns.clone(), of: For::Attempt(attempt), can_fail }));
            }
            Some(narrow::First::Query(query)) => return inner(query),
            None => {}
        }
        let before = query.plan.queries();
        if !before.is_empty() {
            return before.into_iter().find_map(inner);
        }
        let Query { plan, first_of_each, is_repeated, outputs: columns, .. } = query.clone();
        Some((Part { number: self.parts, plan, first_of_each, is_repeated, then }, Running { of, columns, can_fail }))
    }

    /// Whether something that runs right now has to be finished before anything else can be done for a query.
    fn is_waiting(&self, number: usize) -> bool {
        self.running.values().any(|running| match &running.of {
            For::Query(query) => *query == number,
            For::Attempt(attempt) => attempt.reader == number,
            For::Constant(subquery) => self.program.first.iter().any(|first| first.subquery == *subquery && first.query == number),
            For::Result => self.program.root == number,
        })
    }

    /// Whether a query has to stay as it is: because it runs already, or because a later program could need all of its rows.
    fn is_fixed(&self, number: usize) -> bool {
        matches!(self.program.queries[number].named, Some(Named::Table(_))) || self.is_waiting(number)
    }

    fn store(&self, number: usize) -> Then {
        let query = &self.program.queries[number];
        Then::Store { types: query.all_columns().iter().map(|column| column.ty).collect(), columns: query.outputs.clone(), unless: None }
    }

    /// Has to be told for every part that is done.
    pub fn finished(&mut self, part: usize, outcome: Outcome) {
        let Running { of, columns, .. } = self.running.remove(&part).expect("it was running");
        match (of, outcome) {
            (For::Constant(subquery), Outcome::Constant(value)) => {
                self.known.values.insert(subquery, value);
                self.program.first.retain(|first| first.subquery != subquery);
                self.is_outdated = true;
            }
            (For::Query(query), Outcome::Stored(stored)) => {
                self.results.insert(part, (stored, columns));
                let (state, is_shared) = (&self.states[query], self.uses(query) > 1);
                let has_all = |named: &Named| matches!(named, Named::Table(_)) || is_shared && state.passed.is_empty() && state.narrowed_by.is_empty();
                if let Some(named) = self.program.queries[query].named.filter(has_all) {
                    self.named.insert(named, part);
                }
                self.replace(query, part);
            }
            (For::Attempt(attempt), Outcome::Stored(stored)) => {
                self.results.insert(part, (stored, columns));
                self.succeeded(attempt, part);
            }
            (For::Attempt(attempt), Outcome::TooMany) => self.large.push(attempt.plan),
            _ => unreachable!("parts say what should happen with their rows"),
        }
    }

    /// The same for one that has failed. Returns whether there's another way. If not, the statement fails as well.
    pub fn failed(&mut self, part: usize, error: &Error) -> bool {
        let Running { can_fail, .. } = self.running.remove(&part).expect("it was running");
        let is_about_values = error.is_about_row() || matches!(error, Error::SeveralRows | Error::SumOverflow);
        let Some(subquery) = can_fail.filter(|_| is_about_values) else { return false };
        // Then it only runs for what the query around it needs.
        self.known.failed.insert(subquery);
        self.program.first.clear();
        self.is_outdated = true;
        true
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
        needed.extend(self.named.values());
        self.results.retain(|part, _| needed.contains(part));
    }

    /// Whether everything is known for a query, and for all others that it needs.
    fn is_complete(&self, number: usize) -> bool {
        let is_known = |expr: &Expr| expr.find(|part| part.kind == ExprKind::Unknown).is_empty();
        let is_there = |(origin, _): &(&Origin, &Facts)| match origin {
            Origin::Constants(rows) => rows.columns.iter().flatten().all(is_known),
            origin => origin.queries().into_iter().all(|query| self.is_complete(query)) && origin.exprs().into_iter().all(is_known),
        };
        let plan = &self.program.queries[number].plan;
        plan.exprs().into_iter().all(is_known) && plan.tables().iter().all(is_there)
    }
}

impl Planner<'_> {
    /// Changes the program until no rule can make it better.
    fn optimize(&mut self) {
        for round in 0.. {
            debug_assert!(round < MOST_ROUNDS, "the rules don't come to an end: {:?}", self.program);
            let is_better = self.go_up() | self.go_down(rules::DOWN);
            if !is_better || round == MOST_ROUNDS {
                break;
            }
        }
    }

    /// The numbers of all queries that something needs, each one after those that it reads.
    fn order(&self) -> Vec<usize> {
        fn add(program: &Program, number: usize, all: &mut Vec<usize>, seen: &mut [bool]) {
            if !std::mem::replace(&mut seen[number], true) {
                program.queries[number].plan.queries().into_iter().for_each(|inner| add(program, inner, all, seen));
                all.push(number);
            }
        }
        let (mut all, mut seen) = (vec![], vec![false; self.program.queries.len()]);
        self.targets().for_each(|number| add(&self.program, number, &mut all, &mut seen));
        all
    }

    /// The queries whose results aren't just for others.
    fn targets(&self) -> impl Iterator<Item = usize> {
        self.program.first.iter().map(|first| first.query).chain([self.program.root])
    }

    /// Runs the rules that go by what a query reads.
    fn go_up(&mut self) -> bool {
        let mut is_better = false;
        for number in self.order() {
            is_better |= self.apply(rules::UP, number);
        }
        is_better
    }

    /// Finds out what's needed of each query, and runs the rules that go by that.
    fn go_down(&mut self, rules: &[rules::Rule]) -> bool {
        self.states.iter_mut().for_each(|state| state.needs = Needs::default());
        for number in self.targets().collect::<Vec<_>>() {
            self.states[number].needs.add((0..self.program.queries[number].names.len()).collect(), vec![]);
        }
        let mut left = self.order();
        let mut is_better = false;
        while let Some(number) = left.pop() {
            let before = self.program.queries.len();
            is_better |= self.apply(rules, number);
            // Nothing but this query reads the new ones, and the later ones of them can read the others.
            left.extend(before..self.program.queries.len());
            for (inner, columns, conditions) in self.needs_of_inputs(number) {
                self.states[inner].needs.add(columns, conditions);
            }
        }
        is_better
    }

    fn apply(&mut self, rules: &[rules::Rule], number: usize) -> bool {
        let is_on = |rule: &&rules::Rule| rule.of.is_none_or(|optimization| !self.options.without.contains(&optimization));
        let rules: Vec<_> = rules.iter().filter(is_on).map(|rule| rule.apply).collect();
        !self.is_fixed(number) && rules.into_iter().fold(false, |is_better, rule| rule(self, number) | is_better)
    }

    /// How often the result of a query is read.
    fn uses(&self, number: usize) -> usize {
        self.order().into_iter().flat_map(|query| self.program.queries[query].plan.queries()).filter(|query| *query == number).count()
    }

    fn add(&mut self, query: Query) -> usize {
        self.program.queries.push(query);
        self.states.push(State::default());
        self.program.queries.len() - 1
    }

    fn set_plan(&mut self, number: usize, plan: Plan) {
        self.program.queries[number].plan = plan;
        self.states[number].connections = None;
    }

    /// Uses a result that was there before the program, if it has everything that's needed of a query.
    fn reuse(&mut self, number: usize) -> bool {
        let result = self.program.queries[number].named.and_then(|named| self.named.get(&named)).copied();
        let has_all = |result: &usize| self.states[number].needs.columns.iter().all(|column| self.results[result].1.contains(column));
        result.filter(has_all).inspect(|result| self.replace(number, *result)).is_some()
    }

    /// From now on, whoever reads the result of a query gets a stored one.
    fn replace(&mut self, query: usize, result: usize) {
        let (Stored { facts, .. }, columns) = &self.results[&result];
        for (reader, state) in self.program.queries.iter_mut().zip(&mut self.states) {
            let mut change = |origin: &mut Origin, known: &mut Facts| {
                if *origin == Origin::Query(query) {
                    *origin = Origin::Stored(result);
                    known.become_exact(facts, columns);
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
    use crate::{Column, Schema, Statement};

    /// What becomes of a statement before anything has run. `schema_of` looks up a table by name.
    pub fn optimized(sql: &str, schema_of: impl FnMut(&str) -> Schema) -> Program {
        let statement = Statement::new(sql).unwrap();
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
        let statement = Statement::new(sql).unwrap();
        let schema = Schema::new(["k", "x"], Facts::exact(100, vec![Column::any(Type::Int64, true); 2]));
        let schemas = vec![schema; statement.tables().len()];
        let (front_end, options) = (|known: &Known| statement.program(&schemas, known), OptimizerOptions::default());
        let mut planner = Planner::new(&front_end, vec![source; schemas.len()], &options).unwrap();
        let mut all = vec![];
        loop {
            let Part { number, plan, then, .. } = planner.next().unwrap().unwrap();
            all.push(plan_shape(&plan));
            let outcome = match then {
                Then::Return(_) => return all,
                Then::Constant(_, ty) => Outcome::Constant(Expr::constant(7, ty)),
                Then::Store { unless: Some(_), .. } => Outcome::TooMany,
                Then::Store { types, columns, .. } => {
                    let facts = Facts::exact(10, columns.iter().map(|column| Column::any(types[*column], true)).collect());
                    Outcome::Stored(Stored { facts, row: None })
                }
            };
            planner.finished(number, outcome);
        }
    }

    /// The operators of a query, from its tables on. `Query` is the result of another one.
    pub fn shape(program: &Program, number: usize) -> String {
        plan_shape(&program.queries[number].plan)
    }

    fn plan_shape(plan: &Plan) -> String {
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
        assert_eq!(parts("p.k"), all);
        // Here, the program starts with all columns, but nobody needs the last one.
        assert_eq!(parts("(SELECT count(*) FROM b WHERE b.x = p.k AND b.k IN (SELECT k FROM c WHERE c.x = p.n))")[..4], all);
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
