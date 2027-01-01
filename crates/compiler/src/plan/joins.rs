//! How the tables of a query are joined.

use super::{Expr, Facts, Numbering, SortKey, Type};
use crate::Origin;

/// Something that has columns in a join.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinInput {
    /// Each of these is in the tree once. With `keeps_order`, the result has to have the rows in the order of this table, because something after the
    /// join goes by it. Then all others have at most one match for each of its rows.
    Table { origin: Origin, facts: Facts, keeps_order: bool },
    /// A column that's true if there's a row of a table, given the number of its input, and false if an outer join found no match for
    /// it. For values of a table that wouldn't be null otherwise, such as constants of a subquery. It isn't in the tree.
    Present(usize),
    /// The column of a [`JoinKind::Mark`] or [`JoinKind::In`], which has the number of this input.
    Match,
}

impl JoinInput {
    /// How many columns it has.
    pub fn width(&self) -> usize {
        if let JoinInput::Table { facts, .. } = self { facts.columns.len() } else { 1 }
    }

    /// The type of one of them.
    pub fn type_of(&self, column: usize) -> Type {
        if let JoinInput::Table { facts, .. } = self { facts.columns[column].ty } else { Type::Boolean }
    }

    pub fn types(&self) -> impl Iterator<Item = Type> {
        (0..self.width()).map(|column| self.type_of(column))
    }

    /// The same if the inputs have other numbers.
    pub fn with_table(&self, new: impl Fn(usize) -> usize) -> JoinInput {
        if let JoinInput::Present(table) = self { JoinInput::Present(new(*table)) } else { self.clone() }
    }
}

/// How the tables of a query are joined. Conditions are about the columns of all inputs, but can only use those of the tables below.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinTree {
    /// The number of the input.
    Table(usize),
    /// Every combination of rows for which the condition is true, or all of them if there's none. With a single part, it's a filter.
    Inner { parts: Vec<JoinTree>, on: Option<Expr> },
    /// The rows of the left side, and what's known from the right one. Two rows match if the condition is true, so neither false nor
    /// null. Without one, all of them do.
    Other { kind: JoinKind, left: Box<JoinTree>, right: Box<JoinTree>, on: Option<Expr> },
}

/// A single row without columns.
impl Default for JoinTree {
    fn default() -> Self {
        JoinTree::Inner { parts: vec![], on: None }
    }
}

/// Which rows a join returns. If it's `Semi`, `Anti`, `Mark` or `In`, the columns of the right side can only be used in its condition.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinKind {
    /// Each row with all of its matches, or with nulls in place of the right side if there's none.
    Left,
    /// The same, and also the rows of the right side without a match, with nulls in place of the left side.
    Full,
    /// Like `Left`, but a row with several matches is an error.
    Single,
    /// The rows with a match, each of them once.
    Semi,
    /// The rows without a match.
    Anti,
    /// All rows, each of them once. The column of this input says whether there's a match, and is never null.
    Mark(usize),
    /// The same for `x IN (SELECT y ...)`, with `x = y` as the value. The column is true if that's true for a match, and otherwise null
    /// if it's null for one. If there's no match, it's false.
    In(usize, Expr),
    /// Each row with only the best one of its matches, as in `ASOF JOIN`.
    Best(Box<BestMatch>),
}

/// Which match a row gets if there are several, and which rows stay without one.
#[derive(Clone, Debug, PartialEq)]
pub struct BestMatch {
    /// A number of the right side, and whether it's the largest one that's the best. If they are the same in everything, any of them.
    /// Rows where it's null never match.
    pub by: Expr,
    pub is_largest: bool,
    /// If several matches have the same, the first one in this order is the best one. All of these are numbers of the right side as well.
    pub then: Vec<SortKey>,
    /// Whether rows of the left side stay without a match, and those of the right side that aren't the best match of any row.
    pub keeps_left: bool,
    pub keeps_right: bool,
}

impl JoinKind {
    /// Whether rows of the right side stay without one of the left side.
    pub fn keeps_right(&self) -> bool {
        matches!(self, JoinKind::Full) || matches!(self, JoinKind::Best(best) if best.keeps_right)
    }

    /// Whether the result has the columns of the right side, but some rows may have none there.
    pub fn can_miss_right(&self) -> bool {
        matches!(self, JoinKind::Left | JoinKind::Full | JoinKind::Single) || matches!(self, JoinKind::Best(best) if best.keeps_left)
    }

    /// What it needs of its sides in addition to its condition.
    pub fn values(&self) -> Vec<&Expr> {
        match self {
            JoinKind::In(_, value) => vec![value],
            JoinKind::Best(best) => [&best.by].into_iter().chain(best.then.iter().map(|key| &key.expr)).collect(),
            _ => vec![],
        }
    }

    /// The same with another input for its column, and another value.
    pub fn changed(&self, input: &dyn Fn(usize) -> usize, expr: &dyn Fn(&Expr) -> Expr) -> JoinKind {
        match self {
            JoinKind::Mark(number) => JoinKind::Mark(input(*number)),
            JoinKind::In(number, value) => JoinKind::In(input(*number), expr(value)),
            JoinKind::Best(best) => JoinKind::Best(Box::new(BestMatch { by: expr(&best.by), then: best.then.iter().map(|key| key.map(expr)).collect(), ..**best })),
            kind => kind.clone(),
        }
    }
}

impl JoinKind {
    /// The same join and its condition, but without a [`JoinKind::In`]. That's possible if its value can't be null, or if null is as good as false: then it's just one
    /// more condition.
    pub fn as_mark(self, on: Option<Expr>) -> (JoinKind, Option<Expr>) {
        match self {
            JoinKind::In(input, value) => (JoinKind::Mark(input), on.into_iter().chain([value]).reduce(Expr::and)),
            kind => (kind, on),
        }
    }
}

impl JoinTree {
    /// The inputs that are tables, in the order in which they come.
    pub fn tables(&self) -> Vec<usize> {
        match self {
            JoinTree::Table(input) => vec![*input],
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| part.tables()).collect(),
            JoinTree::Other { left, right, .. } => [left.tables(), right.tables()].concat(),
        }
    }

    /// The inputs that say whether there's a match.
    pub fn marks(&self) -> Vec<usize> {
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| part.marks()).collect(),
            JoinTree::Other { kind, left, right, .. } => {
                let own = if let JoinKind::Mark(input) | JoinKind::In(input, _) = kind { vec![*input] } else { vec![] };
                [left.marks(), right.marks(), own].concat()
            }
        }
    }

    /// The inputs whose columns can only be used in the condition of a join, and not after it.
    pub fn only_matched(&self) -> Vec<usize> {
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| part.only_matched()).collect(),
            JoinTree::Other { kind: JoinKind::Left | JoinKind::Full | JoinKind::Single | JoinKind::Best(_), left, right, .. } => [left.only_matched(), right.only_matched()].concat(),
            JoinTree::Other { left, right, .. } => [left.only_matched(), right.tables(), right.marks()].concat(),
        }
    }

    /// All inputs that belong to it: its tables, whether there's a row of them, and its marks.
    pub fn needed(&self, inputs: &[JoinInput], numbering: &Numbering) -> Vec<usize> {
        let (tables, marks) = (self.tables(), self.marks());
        let is_needed = |(number, input): &(usize, &JoinInput)| match input {
            JoinInput::Table { .. } => tables.contains(number),
            JoinInput::Present(table) => tables.contains(table),
            JoinInput::Match => marks.contains(number),
        };
        numbering.inputs().zip(inputs).filter(is_needed).map(|(number, _)| number).collect()
    }

    /// The same tree with other numbers of inputs, and other expressions.
    pub fn changed(&self, input: &dyn Fn(usize) -> usize, expr: &dyn Fn(&Expr) -> Expr) -> JoinTree {
        self.with_conditions(input, expr, expr)
    }

    /// The same, where conditions change in another way than [values](JoinKind::values).
    pub fn with_conditions(&self, input: &dyn Fn(usize) -> usize, condition: &dyn Fn(&Expr) -> Expr, value: &dyn Fn(&Expr) -> Expr) -> JoinTree {
        let part = |part: &JoinTree| part.with_conditions(input, condition, value);
        match self {
            JoinTree::Table(number) => JoinTree::Table(input(*number)),
            JoinTree::Inner { parts, on } => JoinTree::Inner { parts: parts.iter().map(part).collect(), on: on.as_ref().map(condition) },
            JoinTree::Other { kind, left, right, on } => JoinTree::Other { kind: kind.changed(input, value), left: Box::new(part(left)), right: Box::new(part(right)), on: on.as_ref().map(condition) },
        }
    }

    /// The same tree where inputs and columns have other numbers.
    pub fn renumbered(&self, input: &dyn Fn(usize) -> usize, column: &dyn Fn(usize) -> usize) -> JoinTree {
        self.changed(input, &|expr| expr.map_columns(column))
    }

    /// The conditions of all joins, and what else they need.
    pub fn exprs(&self) -> Vec<&Expr> {
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, on } => parts.iter().flat_map(|part| part.exprs()).chain(on).collect(),
            JoinTree::Other { kind, left, right, on } => [left.exprs(), right.exprs(), on.iter().chain(kind.values()).collect()].concat(),
        }
    }

    /// Only the rows for which this is true as well.
    pub fn filtered(self, condition: Expr) -> JoinTree {
        let (parts, on) = if let JoinTree::Inner { parts, on } = self { (parts, on) } else { (vec![self], None) };
        JoinTree::Inner { parts, on: on.into_iter().chain([condition]).reduce(Expr::and) }
    }
}

/// The parts of a condition that all have to be true, if there is one.
pub fn conditions_of(on: &Option<Expr>) -> Vec<Expr> {
    on.iter().flat_map(|on| on.conjuncts()).cloned().collect()
}
