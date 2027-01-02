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

use crate::{Bounds, Column, Estimate, Expr, ExprKind, Facts, Plan, Type, json_values::items::JsonArray, unnest::MonthStep};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

/// What tells subqueries apart: where they are in the statement, as a line and a column.
pub type SubqueryId = (usize, usize);

#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    /// They can read the results of each other, but never in a circle. Nobody may need some of them.
    pub queries: Vec<Query>,
    /// The number of the one whose result is the statement's.
    pub root: usize,
    /// What has to run before the root can be compiled. Once their results are known, there's a new program.
    pub first: Vec<First>,
    /// Whether it has intervals that could turn out to be [large](Known::large_intervals).
    pub has_intervals: bool,
}

impl Program {
    /// Whether it's only the start, because the columns of the result depend on the values that come first. Then the root is one of these.
    pub fn is_only_first(&self) -> bool {
        self.first.iter().any(|first| first.query == self.root)
    }

    /// Returns rows of text that are known already.
    pub fn of_texts(names: &[&str], rows: &[Vec<String>]) -> Program {
        let columns = (0..names.len()).map(|column| rows.iter().map(|row| Expr::text(row[column].as_bytes())).collect()).collect();
        let origin = Origin::Constants(Arc::new(Constants { rows: rows.len(), columns }));
        let facts = Facts::exact(rows.len(), vec![Column::any(Type::Text, false); names.len()]);
        let columns = (0..names.len()).map(|column| Expr::column(column, Type::Text)).collect();
        let plan = Plan::Project { input: Box::new(Plan::Scan { origin, facts }), columns };
        Program { queries: vec![Query::new(plan, names.iter().map(|name| name.to_string()).collect())], root: 0, first: vec![], has_intervals: false }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub plan: Plan,
    /// What a subquery is called in the statement. That's only for people.
    pub label: Option<String>,
    /// The names of its columns, also of those that nobody needs.
    pub names: Vec<String>,
    /// Several columns after each other can be one with a struct for whoever reads it. The types of these, by their numbers if each of them counts once.
    pub composite: BTreeMap<usize, Type>,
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
    /// A subquery in `FROM`.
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
    /// Rows that are calculated from their numbers.
    Progression(Arc<Progression>),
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
    pub added: Added,
    /// About the same table as those columns. If there are several and some have fewer values, these are null after that. For a series, these are numbers about it.
    pub lists: Vec<Expr>,
    /// How many of these belong together, one after the other, because they are [parts of a list of structs](Type::stored_types). They have the same lengths, so as long as one
    /// of them stays, the others can be null if nobody needs their values.
    pub together: Vec<usize>,
    /// Whether a row without any values comes once, with null in place of them.
    pub keeps_rows: bool,
    /// Counted from 1.
    pub has_place: bool,
}

/// What each row is repeated for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Added {
    /// The values of lists.
    Lists,
    /// Those of a series with this type, which are never stored. The numbers have 64 bits: the first value, the step, how many values there are, and one that no
    /// value is after.
    Series(Type),
    /// The same if each value is some months after the one before, or some days in a time zone. The numbers are the first value, one that no value is after, and 1 if there are any, or 0.
    Months(Type, MonthStep),
}

impl Added {
    /// How many of the numbers are needed for making the values. The others only say something about them.
    pub fn needed(self, lists: usize) -> usize {
        if let Added::Series(_) = self { 3 } else { lists }
    }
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

/// Rows for `generate_series`. No memory has them, because whoever reads them can calculate any part.
#[derive(Debug, PartialEq)]
pub struct Progression {
    pub rows: usize,
    /// For each column, what its values are. They have 64 bits.
    pub lines: Vec<Line>,
}

/// The value is `start + number * step`, where the number of the first row is 0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line {
    pub start: i64,
    pub step: i64,
}

impl Line {
    pub fn at(self, row: usize) -> i64 {
        self.start.wrapping_add((row as i64).wrapping_mul(self.step))
    }

    /// Of all values, if there is at least one.
    pub fn bounds(self, rows: usize) -> Bounds {
        let last = self.at(rows - 1);
        Bounds::new(self.start.min(last), self.start.max(last))
    }

    /// The first row whose value isn't smaller than this one, or isn't larger if the values get smaller. It can be after the last one, or before the first.
    fn first_from(self, value: i64) -> i128 {
        let distance = if self.step > 0 { value as i128 - self.start as i128 } else { self.start as i128 - value as i128 };
        let step = self.step.unsigned_abs() as i128;
        distance.div_euclid(step) + (distance.rem_euclid(step) > 0) as i128
    }

    /// The rows whose values are between these two.
    pub fn rows_between(self, min: i64, max: i64, rows: usize) -> Range<usize> {
        if min > max {
            return 0..0;
        }
        let (first, last) = if self.step > 0 { (min, max) } else { (max, min) };
        let step = self.step.unsigned_abs() as i128;
        let distance = if self.step > 0 { last as i128 - self.start as i128 } else { self.start as i128 - last as i128 };
        let within = |row: i128| row.clamp(0, rows as i128) as usize;
        let (start, end) = (within(self.first_from(first)), within(distance.div_euclid(step) + 1));
        start..end.max(start)
    }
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
    /// Whether subqueries over a list are always joined, and never become functions of the list. See [`Optimization::ListFunctions`](crate::Optimization::ListFunctions).
    pub joins_lists: bool,
    /// Tables of the statement for which it's faster to store some rows than to read them again, by their number.
    pub slow_tables: HashSet<usize>,
    /// Whether an interval was longer than 292,000 years, so that its length doesn't fit in 64 bits. All of them have [more room](crate::intervals) then.
    pub large_intervals: bool,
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

    /// The same for reading them. If the values come right from [an array in JSON](Unnested::json), that's one more column. A scan only reads that or the list.
    pub fn to_read(&self) -> Side {
        let mut below = self.below();
        below.columns.extend(self.json().map(|array| array.json));
        below
    }

    /// The array in JSON that the only list is made from, if it is.
    pub fn json(&self) -> Option<JsonArray> {
        let [list] = &self.lists[..] else { return None };
        if self.added == Added::Lists && !self.is_padded() { JsonArray::of(list) } else { None }
    }

    /// Whether some rows have null in place of a value that isn't there.
    pub fn is_padded(&self) -> bool {
        self.keeps_rows || self.added == Added::Lists && self.together.len() > 1
    }

    /// Which lists have to be read, if only some of their values are needed.
    pub fn needed_lists(&self, needs_values: impl Fn(usize) -> bool) -> Vec<usize> {
        let (mut needed, mut start) = (vec![], 0);
        for count in &self.together {
            let some: Vec<usize> = (start..start + count).filter(|number| needs_values(*number)).collect();
            // One of them says how many values there are.
            let is_there = |number: &usize| self.lists[*number].kind != ExprKind::Null;
            needed.extend(if some.is_empty() { vec![(start..start + count).find(is_there).unwrap_or(start)] } else { some });
            start += count;
        }
        needed
    }

    /// The types of all columns.
    pub fn types(&self) -> Vec<Type> {
        let of_list = |list: &Expr| if let Type::List(of) = list.ty { *of } else { unreachable!("only lists have values") };
        let items = match self.added {
            Added::Lists => self.lists.iter().map(of_list).collect(),
            Added::Series(ty) | Added::Months(ty, _) => vec![ty],
        };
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
        let mut columns: Vec<Column> = below.columns[..rows].iter().copied().chain(types[rows..].iter().map(|ty| Column::any(*ty, true))).collect();
        let (mut most, mut usual) = (MOST, USUAL_LENGTH);
        if let Some((count, values)) = self.added.bounds(&below.columns[rows..].iter().map(|column| column.bounds).collect::<Vec<_>>()) {
            columns[rows].bounds = Bounds { nullable: self.keeps_rows, ..values };
            most = usize::try_from(count.max).unwrap_or(0).clamp(self.keeps_rows as usize, Unnested::MOST_ROWS);
            // If their number is limited by something, it's probably somewhere in between.
            usual = if most < 1 << 20 { usize::try_from(count.min).unwrap_or(0).midpoint(most).max(1) } else { USUAL_LENGTH };
        }
        let estimated_rows = Estimate(below.estimated_rows.0.saturating_mul(usual));
        Facts { most_rows: below.most_rows.saturating_mul(most).min(Unnested::MOST_ROWS), estimated_rows, columns }
    }
}

impl Added {
    /// How many values of a series a row can have, and what they can be, given the same for its numbers.
    fn bounds(self, numbers: &[Bounds]) -> Option<(Bounds, Bounds)> {
        let between = |a: Bounds, b: Bounds| Bounds::new(a.min.min(b.min), a.max.max(b.max));
        let along = |goes_up: Option<bool>, first: Bounds, last: Bounds| match goes_up {
            Some(true) => Bounds::new(first.min, last.max.max(first.min)),
            Some(false) => Bounds::new(last.min.min(first.max), first.max),
            None => between(first, last),
        };
        match self {
            Added::Lists => None,
            Added::Series(_) => {
                let goes_up = if numbers[1].min > 0 { Some(true) } else if numbers[1].max < 0 { Some(false) } else { None };
                Some((numbers[2], along(goes_up, numbers[0], numbers[3])))
            }
            Added::Months(ty, step) => {
                let values = along(Some(step.goes_up()), numbers[0], numbers[1]);
                let most = (values.max as i128 - values.min as i128) / step.shortest(ty) + 1;
                Some((Bounds::new(numbers[2].min, i64::try_from(most).unwrap_or(i64::MAX)), values))
            }
        }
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

impl Plan {
    /// How often it reads a table of the statement, by its number.
    pub fn count_reads(&self, table: usize) -> usize {
        let (mut plan, mut count) = (self.clone(), 0);
        for (origin, facts) in plan.tables_mut() {
            origin.for_each(facts, &mut |origin, _| count += (*origin == Origin::Table(table)) as usize);
        }
        count
    }
}

impl Query {
    pub fn new(plan: Plan, names: Vec<String>) -> Self {
        Query { plan, label: None, outputs: (0..names.len()).collect(), names, composite: BTreeMap::new(), named: None, first_of_each: None, is_repeated: false, numbered: None, can_fail_without_reason: None }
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
        self.composite.clear();
    }

    /// The names and types of what it returns, where a struct is a single value.
    pub fn result(&self) -> Vec<(String, Type)> {
        let mut columns = self.names.iter().zip(self.all_columns());
        let mut result: Vec<(String, Type)> = vec![];
        while let Some((name, column)) = columns.next() {
            let ty = self.composite.get(&result.len()).copied();
            // The others are parts of it.
            columns.by_ref().take(ty.map_or(0, |ty| ty.stored_types().len() - 1)).for_each(drop);
            result.push((name.clone(), ty.unwrap_or(column.ty)));
        }
        result
    }

    /// Of the columns that its plan makes.
    pub fn types(&self) -> Vec<Type> {
        self.columns().iter().map(|column| column.ty).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_of_a_line() {
        let ends = [i64::MIN, i64::MIN + 1, -7, -1, 0, 1, 2, 5, 9, 10, 11, 100, i64::MAX - 1, i64::MAX];
        for (start, step, rows) in [(1, 3, 4), (10, -4, 3), (0, 1, 11), (i64::MIN, i64::MAX, 3), (i64::MAX, i64::MIN, 2), (i64::MAX - 5, 2, 3), (7, 1, 1)] {
            let line = Line { start, step };
            let values: Vec<i64> = (0..rows).map(|row| line.at(row)).collect();
            let bounds = line.bounds(rows);
            assert_eq!((bounds.min, bounds.max), (*values.iter().min().unwrap(), *values.iter().max().unwrap()));
            for (min, max) in ends.iter().flat_map(|min| ends.iter().map(move |max| (*min, *max))) {
                let expected: Vec<usize> = (0..rows).filter(|row| (min..=max).contains(&values[*row])).collect();
                assert_eq!(line.rows_between(min, max, rows).collect::<Vec<_>>(), expected, "{line:?} between {min} and {max}");
            }
        }
    }
}
