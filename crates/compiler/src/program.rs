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
//! [optimizer](crate::optimizer).

use crate::{Expr, ExprKind, Facts, Plan, Schema, Type, plan::Numbering};
use std::{
    collections::{HashMap, HashSet},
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
    pub fn row() -> (Origin, Facts) {
        let facts = Facts::exact(1, vec![]);
        (Origin::Constants(Arc::new(Constants { rows: 1, columns: vec![] })), facts)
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
        let are_known = |(origin, _): &(&Origin, &Facts)| if let Origin::Constants(rows) = origin { rows.columns.iter().flatten().all(is_known) } else { true };
        self.plan.exprs().into_iter().all(is_known) && self.plan.tables().iter().all(are_known)
    }
}

impl Program {
    /// Whether everything is known for a query, and for all others that it needs.
    pub fn can_run(&self, number: usize) -> bool {
        let query = &self.queries[number];
        let needed = |origin: &Origin| origin.queries().iter().all(|number| self.can_run(*number));
        query.is_complete() && query.plan.tables().into_iter().all(|(origin, _)| needed(origin))
    }
}

impl Plan {
    /// The queries whose results it reads, each with the numbers of its columns.
    pub fn queries(&self) -> Vec<(usize, Range<usize>)> {
        let columns: Vec<Range<usize>> = match self.source() {
            Plan::Join { inputs, .. } => {
                let numbering = Numbering::new(inputs);
                self.numbers_of_tables().into_iter().map(|input| numbering.columns_of(input)).collect()
            }
            _ => self.tables().iter().map(|(_, facts)| 0..facts.columns.len()).collect(),
        };
        let queries = |((origin, _), columns): ((&Origin, &Facts), Range<usize>)| origin.queries().iter().map(|query| (*query, columns.clone())).collect::<Vec<_>>();
        self.tables().into_iter().zip(columns).flat_map(queries).collect()
    }
}
