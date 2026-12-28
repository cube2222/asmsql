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
//! The front end makes a query for each subquery that can't be merged into the one around it. What happens with them after that is up to the
//! [`Planner`](crate::Planner).

use crate::{Column, Estimate, Expr, Facts, Plan, Type};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// What tells subqueries apart: where they are in the statement, as a line and a column.
pub type SubqueryId = (usize, usize);

#[derive(Debug, PartialEq)]
pub struct Program {
    /// They can read the results of each other, but never in a circle. Nobody may need some of them.
    pub queries: Vec<Query>,
    /// The number of the one whose result is the statement's.
    pub root: usize,
    /// What has to run before the root can be compiled. Once their results are known, there's a new program.
    pub first: Vec<First>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub plan: Plan,
    /// The names of its columns, also of those that nobody needs.
    pub names: Vec<String>,
    /// Which of these its plan really makes.
    pub outputs: Vec<usize>,
    /// If a later program may need its result as well.
    pub named: Option<Named>,
    /// If only some rows of each group are needed.
    pub first_of_each: Option<FirstOfEach>,
    /// Whether the last column isn't a part of the result, but says how many times each row comes.
    pub is_repeated: bool,
    /// A column whose values in the plan don't matter. The stored result has the number of each row there, counted from 0.
    pub numbered: Option<usize>,
    /// If it calculates more than what's needed, so that it may fail for no reason. Then the subquery has to run in another way, see
    /// [`Known::failed`].
    pub can_fail_without_reason: Option<SubqueryId>,
}

/// What stays the same in all programs of a statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Named {
    /// A subquery from `WITH`.
    Subquery(SubqueryId),
    /// All rows of a table that can't be read again, by its number in the statement.
    Table(usize),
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
    /// The result of a query that has run already, by the number of the [part](crate::Part) that it was.
    Stored(usize),
    /// The rows of several tables, one after the other. All of them have the same types.
    Union { sides: Vec<Side>, compared: Option<Compared> },
    /// The rows of a table, once for each value of a list.
    Unnested(Box<Unnested>),
    /// Only some rows of a table.
    Chosen(Box<Chosen>),
    /// Rows that are a part of the statement.
    Constants(Arc<Constants>),
    /// All rounds of a subquery that uses itself.
    Recursion(Recursion),
    /// Within such a one, the rows of the round before. A copy of the query for each round reads the stored ones instead.
    LastRound(SubqueryId),
    /// The rows that a join returns, for what comes after it. They only exist while it runs.
    Joined,
}

/// A subquery from `WITH RECURSIVE`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Recursion {
    pub id: SubqueryId,
    /// The query for its second part. It never runs itself, because there's a copy for each round. So it only says what's true for all of them.
    pub next: usize,
    /// Whether rows are left out that came in an earlier round, or in the same one.
    pub is_distinct: bool,
    pub rounds: Rounds,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rounds {
    /// This query is its first part.
    First(usize),
    /// The parts that have all rows so far, and those of the last round. Once it's there, the query for the next round.
    SoFar { all: usize, last: usize, next: Option<usize> },
}

/// One of the tables whose rows come one after the other.
#[derive(Clone, Debug, PartialEq)]
pub struct Side {
    pub origin: Origin,
    pub facts: Facts,
    /// Which of its rows are read.
    pub filter: Option<Expr>,
    /// What the columns of all sides are in this one.
    pub columns: Vec<Expr>,
}

/// The values of lists as rows. The columns are those of the rows below, one for each list, and then the place of each value, if that's needed.
#[derive(Clone, Debug, PartialEq)]
pub struct Unnested {
    /// The rows, and the columns that are needed of them.
    pub side: Side,
    /// About the same table as those columns. If there are several and some have fewer values, these are null after that.
    pub lists: Vec<Expr>,
    /// Whether a row without any values comes once, with null in place of them.
    pub keeps_rows: bool,
    /// Counted from 1.
    pub has_place: bool,
}

/// Rows of a table for which another query has found out that they are the only ones that are needed.
#[derive(Clone, Debug, PartialEq)]
pub struct Chosen {
    /// A table of the statement, or a stored result, so that it's the same each time.
    pub of: Origin,
    /// The first column of this has the [places](crate::ExprKind::Place) of the rows, each of them once.
    pub by: Origin,
    /// What's known about that.
    pub places: Facts,
}

/// Which rows of two sides make a difference, for `INTERSECT` and `EXCEPT`. Going by all of their columns but the first one, which only says
/// which side a row is from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Compared {
    /// Those of the second side only do if the first one has the same.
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
    pub fn row() -> (Origin, Facts) {
        (Origin::Constants(Arc::new(Constants { rows: 1, columns: vec![] })), Facts::exact(1, vec![]))
    }

    /// The same for a table without rows, whose columns have these types.
    pub fn nothing(types: impl IntoIterator<Item = Type>) -> (Origin, Facts) {
        let columns: Vec<Column> = types.into_iter().map(|ty| Column::any(ty, false)).collect();
        (Origin::Constants(Arc::new(Constants { rows: 0, columns: vec![vec![]; columns.len()] })), Facts::exact(0, columns))
    }
}

/// A query that has to run first.
#[derive(Clone, Copy, Debug, PartialEq)]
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

/// What the front end has to know about subqueries that ran already, and about tables.
#[derive(Debug, Default)]
pub struct Known {
    /// Their values as constants.
    pub values: HashMap<SubqueryId, Expr>,
    /// Those that failed when they ran for all of their keys. They only run for the ones that outer rows have then.
    pub failed: HashSet<SubqueryId>,
    /// Whether all of them should do that. For tests.
    pub all_failed: bool,
    /// Tables of the statement for which it's faster to store some rows than to read them again, by their number.
    pub slow_tables: HashSet<usize>,
}

impl Side {
    /// All rows and columns of a table with these types.
    pub fn whole(origin: Origin, facts: Facts) -> Self {
        let columns = facts.columns.iter().enumerate().map(|(number, column)| Expr::column(number, column.ty)).collect();
        Side { origin, facts, filter: None, columns }
    }

    /// Everything that's calculated while it's read.
    fn exprs(&self) -> Vec<&Expr> {
        self.columns.iter().chain(&self.filter).chain(self.origin.exprs()).collect()
    }
}

impl Unnested {
    /// With more rows than this, some counts could be wrong.
    pub const MOST_ROWS: usize = u32::MAX as usize;

    /// The rows below with the lists as more columns.
    pub fn below(&self) -> Side {
        let columns = self.side.columns.iter().chain(&self.lists).cloned().collect();
        Side { columns, ..self.side.clone() }
    }

    /// The types of all columns.
    pub fn types(&self) -> Vec<Type> {
        let items = self.lists.iter().map(|list| if let Type::List(of) = list.ty { *of } else { unreachable!("only lists have values") });
        self.side.columns.iter().map(|column| column.ty).chain(items).chain(self.has_place.then_some(Type::Int64)).collect()
    }

    /// What's known about its rows, given the same for those below.
    pub fn facts(&self, below: &Facts) -> Facts {
        /// Of a single list, because each of them has less than 4 GB.
        const MOST: usize = 1 << 30;
        /// If there are more in total, whoever reads them [fails](Unnested::MOST_ROWS). A larger number would rule out plans that are possible.
        const _: () = assert!(Unnested::MOST_ROWS >= MOST);
        let rows = self.side.columns.len();
        let types = self.types();
        let columns = below.columns[..rows].iter().copied().chain(types[rows..].iter().map(|ty| Column::any(*ty, true)));
        let estimated_rows = Estimate(below.estimated_rows.0.saturating_mul(USUAL_LENGTH));
        Facts { most_rows: below.most_rows.saturating_mul(MOST).min(Unnested::MOST_ROWS), estimated_rows, columns: columns.collect() }
    }
}

/// How many values a list has if nobody has looked at it. That's only a guess.
const USUAL_LENGTH: usize = 4;

impl Origin {
    /// The numbers of the queries that have to run before this can be read.
    pub fn queries(&self) -> Vec<usize> {
        match self {
            Origin::Query(number) => vec![*number],
            Origin::Union { sides, .. } => sides.iter().flat_map(|side| side.origin.queries()).collect(),
            Origin::Recursion(Recursion { next, rounds, .. }) => match rounds {
                Rounds::First(first) => vec![*first, *next],
                Rounds::SoFar { next: round, .. } => [*next].into_iter().chain(*round).collect(),
            },
            Origin::Unnested(of) => of.side.origin.queries(),
            Origin::Chosen(chosen) => [chosen.of.queries(), chosen.by.queries()].concat(),
            _ => vec![],
        }
    }

    /// The numbers of the parts whose results it reads.
    pub fn stored(&self) -> Vec<usize> {
        match self {
            Origin::Stored(number) => vec![*number],
            Origin::Union { sides, .. } => sides.iter().flat_map(|side| side.origin.stored()).collect(),
            Origin::Recursion(Recursion { rounds: Rounds::SoFar { all, last, .. }, .. }) => vec![*all, *last],
            Origin::Unnested(of) => of.side.origin.stored(),
            Origin::Chosen(chosen) => [chosen.of.stored(), chosen.by.stored()].concat(),
            _ => vec![],
        }
    }

    /// Everything that's calculated while it's read.
    pub fn exprs(&self) -> Vec<&Expr> {
        match self {
            Origin::Union { sides, .. } => sides.iter().flat_map(Side::exprs).collect(),
            Origin::Unnested(of) => of.side.exprs().into_iter().chain(&of.lists).collect(),
            _ => vec![],
        }
    }

    /// Changes it and those that it's made of, together with what's known about their rows.
    pub fn for_each(&mut self, facts: &mut Facts, change: &mut dyn FnMut(&mut Origin, &mut Facts)) {
        match self {
            Origin::Union { sides, .. } => sides.iter_mut().for_each(|side| side.origin.for_each(&mut side.facts, change)),
            Origin::Unnested(of) => of.side.origin.for_each(&mut of.side.facts, change),
            Origin::Chosen(chosen) => {
                chosen.of.for_each(facts, change);
                chosen.by.for_each(&mut chosen.places, change);
                facts.most_rows = facts.most_rows.min(chosen.places.most_rows);
                facts.estimated_rows = facts.estimated_rows.min(chosen.places.estimated_rows);
            }
            _ => {}
        }
        change(self, facts);
    }
}

impl Query {
    pub fn new(plan: Plan, names: Vec<String>) -> Self {
        Query { plan, outputs: (0..names.len()).collect(), names, named: None, first_of_each: None, is_repeated: false, numbered: None, can_fail_without_reason: None }
    }

    /// What its plan returns.
    pub fn columns(&self) -> &[Expr] {
        let Plan::Project { columns, .. } = &self.plan else { unreachable!("the front end picks columns at the end") };
        columns
    }

    /// The same with all columns that have a name. Those that its plan doesn't make are null.
    pub fn all_columns(&self) -> Vec<Expr> {
        let column = |number: usize| self.outputs.binary_search(&number).map_or(Expr::null(Type::Int32), |position| self.columns()[position].clone());
        (0..self.names.len()).map(column).collect()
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
}
