//! Makes the tree of joins simpler, before anything is decided about it.
//!
//! - If a condition above an outer join is never true for rows without a match, there's no need to keep these.
//! - If a condition asks whether there's a match, it's a semi or an anti join. `a LEFT JOIN b ON a.x = b.x WHERE b.x IS NULL` is another
//!   way to write the latter.

use crate::{Bounds, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Type};
use std::collections::{BTreeMap, BTreeSet};

/// A simpler tree that gives the same rows.
pub struct Simplified {
    pub tree: JoinTree,
    /// The columns that conditions have decided about. They aren't in the tree anymore.
    pub known: BTreeMap<usize, Known>,
}

/// What a condition says about a column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Known {
    /// Whether there's a match.
    Match(bool),
    Null,
}

/// What a tree is about.
struct Simplifier<'a> {
    inputs: &'a [JoinInput],
    /// The number of the first column of each input.
    first: Vec<usize>,
    /// The columns that an outer join could leave without a value.
    missing: BTreeSet<usize>,
    known: BTreeMap<usize, Known>,
}

pub fn simplified(tree: &JoinTree, inputs: &[JoinInput]) -> Simplified {
    let mut next = 0;
    let first = inputs.iter().map(|input| {
        next += input.width();
        next - input.width()
    });
    let mut simplifier = Simplifier { inputs, first: first.collect(), missing: BTreeSet::new(), known: BTreeMap::new() };
    simplifier.missing = simplifier.columns_without_match(tree);
    let tree = simplifier.simplify(tree.clone(), &[]);
    let tree = if simplifier.known.is_empty() { tree } else { simplifier.with_constants(tree, &BTreeSet::new()) };
    Simplified { tree, known: simplifier.known }
}

impl Simplifier<'_> {
    /// The columns of all tables in a tree, and those that its joins add.
    fn columns(&self, tree: &JoinTree) -> BTreeSet<usize> {
        let of_input = |input: usize| self.first[input]..self.first[input] + self.inputs[input].width();
        match tree {
            JoinTree::Table(input) => of_input(*input).collect(),
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| self.columns(part)).collect(),
            JoinTree::Other { kind, left, right, .. } => {
                let own = if let JoinKind::Mark(input) | JoinKind::In(input, _) = kind { of_input(*input) } else { 0..0 };
                self.columns(left).into_iter().chain(self.columns(right)).chain(own).collect()
            }
        }
    }

    fn columns_without_match(&self, tree: &JoinTree) -> BTreeSet<usize> {
        match tree {
            JoinTree::Table(_) => BTreeSet::new(),
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| self.columns_without_match(part)).collect(),
            JoinTree::Other { kind: JoinKind::Full, .. } => self.columns(tree),
            JoinTree::Other { kind: JoinKind::Left | JoinKind::Single, left, right, .. } => &self.columns_without_match(left) | &self.columns(right),
            JoinTree::Other { left, right, .. } => &self.columns_without_match(left) | &self.columns_without_match(right),
        }
    }

    /// Whether a condition can be null, going by the tables.
    fn can_be_null(&self, condition: &Expr) -> bool {
        condition.bounds(&|column| Bounds { nullable: self.is_nullable(column) || self.missing.contains(&column), ..Bounds::ANY }).nullable
    }

    /// Whether rows without a side of a join never pass these conditions.
    fn is_needed(&self, side: &JoinTree, conditions: &[Expr]) -> bool {
        let missing = self.columns(side);
        // Whether there's a row says the same.
        let present = self.inputs.iter().zip(&self.first).filter(|(input, _)| matches!(input, JoinInput::Present(table) if missing.contains(&self.first[*table])));
        let present: BTreeSet<usize> = present.map(|(_, column)| *column).collect();
        conditions.iter().any(|condition| condition.needs(&|column| missing.contains(&column), &|column| present.contains(&column)))
    }

    /// `conditions` are true for all rows that something above needs.
    fn simplify(&mut self, tree: JoinTree, conditions: &[Expr]) -> JoinTree {
        let with = |on: &Option<Expr>| [conditions, &conjuncts(on)].concat();
        match tree {
            JoinTree::Table(_) => tree,
            JoinTree::Inner { parts, on } => {
                let mut own = conjuncts(&on);
                let parts = parts.into_iter().map(|part| self.decided(part, &mut own)).collect::<Vec<_>>();
                let all = [conditions, &own].concat();
                let parts = parts.into_iter().map(|part| self.simplify(part, &all)).collect();
                flat(parts, own)
            }
            JoinTree::Other { kind: JoinKind::Left, left, right, on } if self.is_needed(&right, conditions) => self.simplify(flat(vec![*left, *right], conjuncts(&on)), conditions),
            JoinTree::Other { kind: JoinKind::Full, left, right, on } if self.is_needed(&right, conditions) => {
                self.simplify(JoinTree::Other { kind: JoinKind::Left, left: right, right: left, on }, conditions)
            }
            JoinTree::Other { kind: JoinKind::Full, left, right, on } if self.is_needed(&left, conditions) => {
                self.simplify(JoinTree::Other { kind: JoinKind::Left, left, right, on }, conditions)
            }
            JoinTree::Other { kind, left, right, on } => {
                let (for_left, for_right) = match kind {
                    JoinKind::Full => (vec![], vec![]),
                    JoinKind::Semi => (with(&on), conjuncts(&on)),
                    _ => (conditions.to_vec(), conjuncts(&on)),
                };
                let (left, right) = (self.simplify(*left, &for_left), self.simplify(*right, &for_right));
                JoinTree::Other { kind, left: Box::new(left), right: Box::new(right), on }
            }
        }
    }

    /// If a join only adds a column that says whether there's a match, and one of the conditions decides about it, this leaves out the
    /// condition.
    fn decided(&mut self, tree: JoinTree, conditions: &mut Vec<Expr>) -> JoinTree {
        let JoinTree::Other { kind, left, right, on } = tree else { return tree };
        let left = Box::new(self.decided(*left, conditions));
        if kind == JoinKind::Left && self.has_no_match(&right, &on, conditions) {
            let columns = self.columns(&right);
            self.known.extend(columns.into_iter().map(|column| (column, Known::Null)));
            return JoinTree::Other { kind: JoinKind::Anti, left, right, on };
        }
        let (JoinKind::Mark(input) | JoinKind::In(input, _)) = kind else { return JoinTree::Other { kind, left, right, on } };
        let column = self.first[input];
        let decides = |condition: &Expr| match &condition.kind {
            ExprKind::Column(number) if *number == column => Some(true),
            ExprKind::Not(of) if of.kind == ExprKind::Column(column) => Some(false),
            _ => None,
        };
        let has_match = conditions.iter().find_map(decides);
        let (kind, on) = match (kind, has_match) {
            // Without a value that can be null, or if that's as good as false, it's one more condition.
            (JoinKind::In(_, value), _) if has_match == Some(true) || !self.can_be_null(&value) => {
                (JoinKind::Mark(input), Some(conjuncts(&on).into_iter().chain([value]).reduce(Expr::and).expect("there's at least the value")))
            }
            (kind, _) => (kind, on),
        };
        let (Some(has_match), JoinKind::Mark(_)) = (has_match, &kind) else { return JoinTree::Other { kind, left, right, on } };
        conditions.retain(|condition| decides(condition) != Some(has_match));
        self.known.insert(column, Known::Match(has_match));
        JoinTree::Other { kind: if has_match { JoinKind::Semi } else { JoinKind::Anti }, left, right, on }
    }
}

impl Simplifier<'_> {
    /// Puts constants in place of the columns that conditions have decided about, apart from some of them.
    fn with_constants(&self, tree: JoinTree, except: &BTreeSet<usize>) -> JoinTree {
        let ty = |column: usize| {
            let input = self.first.partition_point(|first| *first <= column) - 1;
            if let JoinInput::Table { schema, .. } = &self.inputs[input] { schema.columns[column - self.first[input]].ty } else { Type::Boolean }
        };
        let change = |expr: Expr, except: &BTreeSet<usize>| expr.with_columns(&|column| match self.known.get(&column).filter(|_| !except.contains(&column)) {
            Some(Known::Match(value)) => Expr::constant(*value as i64, Type::Boolean),
            Some(Known::Null) => Expr::null(ty(column)),
            None => Expr::column(column, ty(column)),
        });
        match tree {
            JoinTree::Table(_) => tree,
            JoinTree::Inner { parts, on } => {
                JoinTree::Inner { parts: parts.into_iter().map(|part| self.with_constants(part, except)).collect(), on: on.map(|on| change(on, except)) }
            }
            JoinTree::Other { kind, left, right, on } => {
                // To find out that nothing matches, it still has to look at the right side.
                let within = &self.columns(&right) | except;
                let kind = if let JoinKind::In(input, value) = kind { JoinKind::In(input, change(value, &within)) } else { kind };
                let right = Box::new(self.with_constants(*right, &within));
                JoinTree::Other { kind, left: Box::new(self.with_constants(*left, except)), right, on: on.map(|on| change(on, &within)) }
            }
        }
    }

    /// Whether the conditions rule out all rows with a match on this side: something has to be null there that is never null if there's a
    /// match.
    fn has_no_match(&self, right: &JoinTree, on: &Option<Expr>, conditions: &[Expr]) -> bool {
        // Only for tables. Whatever else their joins know would have to become null as well.
        if !matches!(right, JoinTree::Table(_)) && !matches!(right, JoinTree::Inner { parts, .. } if matches!(parts[..], [JoinTree::Table(_)])) {
            return false;
        }
        let columns = self.columns(right);
        let is_absent = |condition: &Expr| {
            let ExprKind::IsNull(value) = &condition.kind else { return false };
            let ExprKind::Column(number) = value.kind else { return false };
            let is_needed = conjuncts(on).iter().any(|condition| condition.needs(&|column| column == number, &|_| false));
            columns.contains(&number) && (is_needed || !self.is_nullable(number))
        };
        conditions.iter().any(is_absent)
    }

    /// Going by the tables, and not by outer joins.
    fn is_nullable(&self, column: usize) -> bool {
        let input = self.first.partition_point(|first| *first <= column) - 1;
        if let JoinInput::Table { schema, .. } = &self.inputs[input] { schema.columns[column - self.first[input]].nullable } else { false }
    }
}

pub fn conjuncts(on: &Option<Expr>) -> Vec<Expr> {
    on.iter().flat_map(|on| on.conjuncts()).cloned().collect()
}

/// An inner join, which also has the parts of the inner joins in it.
fn flat(parts: Vec<JoinTree>, mut conditions: Vec<Expr>) -> JoinTree {
    let mut all = vec![];
    for part in parts {
        match part {
            JoinTree::Inner { parts, on } => {
                all.extend(parts);
                conditions.extend(conjuncts(&on));
            }
            part => all.push(part),
        }
    }
    JoinTree::Inner { parts: all, on: conditions.into_iter().reduce(Expr::and) }
}
