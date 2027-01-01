//! Makes the tree of joins simpler, before anything is decided about it.
//!
//! - If a condition above an outer join is never true for rows without a match, there's no need to keep these.
//! - If a condition asks whether there's a match, it's a semi or an anti join. `a LEFT JOIN b ON a.x = b.x WHERE b.x IS NULL` is another
//!   way to write the latter.

use crate::{BestMatch, Bounds, Expr, ExprKind, JoinInput, JoinKind, JoinTree, plan::{Numbering, conditions_of}};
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
    numbering: Numbering,
    /// The columns that an outer join could leave without a value.
    missing: BTreeSet<usize>,
    known: BTreeMap<usize, Known>,
}

pub fn simplified(tree: &JoinTree, inputs: &[JoinInput]) -> Simplified {
    let mut simplifier = Simplifier { inputs, numbering: Numbering::new(inputs), missing: BTreeSet::new(), known: BTreeMap::new() };
    simplifier.missing = simplifier.columns_without_match(tree);
    let tree = simplifier.simplify(tree.clone(), &[]);
    // Joins that could leave them out may be gone by now.
    let present = tables_in_all_rows(&tree);
    let decided = inputs.iter().enumerate().filter(|(_, input)| matches!(input, JoinInput::Present(table) if present.contains(table))).map(|(input, _)| (simplifier.first(input), Known::Match(true)));
    let decided: Vec<(usize, Known)> = decided.collect();
    simplifier.known.extend(decided);
    let tree = if simplifier.known.is_empty() { tree } else { simplifier.with_constants(tree, &BTreeSet::new()) };
    Simplified { tree, known: simplifier.known }
}

/// The tables that every row of the result has a row of.
fn tables_in_all_rows(tree: &JoinTree) -> BTreeSet<usize> {
    match tree {
        JoinTree::Table(input) => BTreeSet::from([*input]),
        JoinTree::Inner { parts, .. } => parts.iter().flat_map(tables_in_all_rows).collect(),
        JoinTree::Other { kind, left, .. } => if kind.keeps_right() { BTreeSet::new() } else { tables_in_all_rows(left) },
    }
}

impl Simplifier<'_> {
    /// The first column of an input.
    fn first(&self, input: usize) -> usize {
        self.numbering.columns_of(input).start
    }

    /// The columns of all tables in a tree, and those that its joins add.
    fn columns(&self, tree: &JoinTree) -> BTreeSet<usize> {
        match tree {
            JoinTree::Table(input) => self.numbering.columns_of(*input).collect(),
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| self.columns(part)).collect(),
            JoinTree::Other { kind, left, right, .. } => {
                let own = if let JoinKind::Mark(input) | JoinKind::In(input, _) = kind { self.numbering.columns_of(*input) } else { 0..0 };
                self.columns(left).into_iter().chain(self.columns(right)).chain(own).collect()
            }
        }
    }

    fn columns_without_match(&self, tree: &JoinTree) -> BTreeSet<usize> {
        match tree {
            JoinTree::Table(_) => BTreeSet::new(),
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| self.columns_without_match(part)).collect(),
            JoinTree::Other { kind, left, right, .. } => {
                let of = |side: &JoinTree, can_be_missing: bool| if can_be_missing { self.columns(side) } else { self.columns_without_match(side) };
                &of(left, kind.keeps_right()) | &of(right, kind.can_miss_right())
            }
        }
    }

    /// Whether a condition can be null, going by the tables.
    fn can_be_null(&self, condition: &Expr) -> bool {
        condition.bounds(&|column| Bounds { nullable: self.is_nullable(column) || self.missing.contains(&column), ..Bounds::ANY }).nullable
    }

    /// The columns that say whether there's a row of the tables with these columns.
    fn present(&self, columns: &BTreeSet<usize>) -> BTreeSet<usize> {
        let present = self.inputs.iter().enumerate().filter(|(_, input)| matches!(input, JoinInput::Present(table) if columns.contains(&self.first(*table))));
        present.map(|(input, _)| self.first(input)).collect()
    }

    /// Whether rows without a side of a join never pass these conditions.
    fn is_needed(&self, side: &JoinTree, conditions: &[Expr]) -> bool {
        let missing = self.columns(side);
        // Whether there's a row says the same.
        let present = self.present(&missing);
        conditions.iter().any(|condition| condition.needs(&|column| missing.contains(&column), &|column| present.contains(&column)))
    }

    /// `conditions` are true for all rows that something above needs.
    fn simplify(&mut self, tree: JoinTree, conditions: &[Expr]) -> JoinTree {
        let with = |on: &Option<Expr>| [conditions, &conditions_of(on)].concat();
        match tree {
            JoinTree::Table(_) => tree,
            JoinTree::Inner { parts, on } => {
                let mut own = conditions_of(&on);
                let parts = parts.into_iter().map(|part| self.decided(part, &mut own)).collect::<Vec<_>>();
                let all = [conditions, &own].concat();
                let parts = parts.into_iter().map(|part| self.simplify(part, &all)).collect();
                flat(parts, own)
            }
            JoinTree::Other { kind: JoinKind::Left, left, right, on } if self.is_needed(&right, conditions) => self.simplify(flat(vec![*left, *right], conditions_of(&on)), conditions),
            JoinTree::Other { kind: JoinKind::Full, left, right, on } if self.is_needed(&right, conditions) => {
                self.simplify(JoinTree::Other { kind: JoinKind::Left, left: right, right: left, on }, conditions)
            }
            JoinTree::Other { kind: JoinKind::Full, left, right, on } if self.is_needed(&left, conditions) => {
                self.simplify(JoinTree::Other { kind: JoinKind::Left, left, right, on }, conditions)
            }
            // It's still only the best match.
            JoinTree::Other { kind: JoinKind::Best(best), left, right, on } if best.keeps_left && self.is_needed(&right, conditions) => {
                self.simplify(JoinTree::Other { kind: JoinKind::Best(Box::new(BestMatch { keeps_left: false, ..*best })), left, right, on }, conditions)
            }
            JoinTree::Other { kind: JoinKind::Best(best), left, right, on } if best.keeps_right && self.is_needed(&left, conditions) => {
                self.simplify(JoinTree::Other { kind: JoinKind::Best(Box::new(BestMatch { keeps_right: false, ..*best })), left, right, on }, conditions)
            }
            JoinTree::Other { kind, left, right, on } => {
                let (kind, on) = self.without_in(kind, on, false);
                let (for_left, for_right) = match &kind {
                    kind if kind.keeps_right() => (vec![], vec![]),
                    JoinKind::Semi => (with(&on), conditions_of(&on)),
                    JoinKind::Best(best) if !best.keeps_left => (with(&on), conditions_of(&on)),
                    _ => (conditions.to_vec(), conditions_of(&on)),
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
        // If rows of the right side stay without a match, all rows of the left side have to be there until it's known which ones have one. The conditions only come after that.
        let left = if kind.keeps_right() { left } else { Box::new(self.decided(*left, conditions)) };
        if kind == JoinKind::Left && self.has_no_match(&right, &on, conditions) {
            let columns = self.columns(&right);
            // What a subquery calculates is null without its row as well, even if it's a constant.
            self.known.extend(self.present(&columns).into_iter().map(|column| (column, Known::Match(false))));
            self.known.extend(columns.into_iter().map(|column| (column, Known::Null)));
            return JoinTree::Other { kind: JoinKind::Anti, left, right, on };
        }
        let (JoinKind::Mark(input) | JoinKind::In(input, _)) = kind else { return JoinTree::Other { kind, left, right, on } };
        let column = self.first(input);
        let decides = |condition: &Expr| match &condition.kind {
            ExprKind::Column(number) if *number == column => Some(true),
            ExprKind::Not(of) if of.kind == ExprKind::Column(column) => Some(false),
            _ => None,
        };
        let has_match = conditions.iter().find_map(decides);
        let (kind, on) = self.without_in(kind, on, has_match == Some(true));
        let (Some(has_match), JoinKind::Mark(_)) = (has_match, &kind) else { return JoinTree::Other { kind, left, right, on } };
        conditions.retain(|condition| decides(condition) != Some(has_match));
        self.known.insert(column, Known::Match(has_match));
        JoinTree::Other { kind: if has_match { JoinKind::Semi } else { JoinKind::Anti }, left, right, on }
    }

    /// Without a value that can be null, or if that's as good as false, a [`JoinKind::In`] just has one more condition.
    fn without_in(&self, kind: JoinKind, on: Option<Expr>, null_is_false: bool) -> (JoinKind, Option<Expr>) {
        match &kind {
            JoinKind::In(_, value) if !null_is_false && self.can_be_null(value) => (kind, on),
            _ => kind.as_mark(on),
        }
    }
}

impl Simplifier<'_> {
    /// Puts constants in place of the columns that conditions have decided about, apart from some of them.
    fn with_constants(&self, tree: JoinTree, except: &BTreeSet<usize>) -> JoinTree {
        let ty = |column: usize| self.numbering.type_of(column);
        let change = |expr: Expr, except: &BTreeSet<usize>| {
            let is_known = |column: &usize| self.known.contains_key(column) && !except.contains(column);
            if !expr.column_numbers().iter().any(is_known) {
                return expr;
            }
            let changed = expr.with_columns(&|column| match self.known.get(&column).filter(|_| !except.contains(&column)) {
                Some(Known::Match(value)) => Expr::constant(*value as i64, crate::Type::Boolean),
                Some(Known::Null) => Expr::null(ty(column)),
                None => Expr::column(column, ty(column)),
            });
            // Such as `CASE WHEN true THEN x END`.
            changed.simplified(&|_| Bounds::UNKNOWN)
        };
        match tree {
            JoinTree::Table(_) => tree,
            JoinTree::Inner { parts, on } => {
                JoinTree::Inner { parts: parts.into_iter().map(|part| self.with_constants(part, except)).collect(), on: on.map(|on| change(on, except)) }
            }
            JoinTree::Other { kind, left, right, on } => {
                // If it was decided that this join has no matches, its right side is null for everything else. But to find that out, it still has to look at
                // what's in there.
                let own = self.columns(&right);
                let has_no_match = own.iter().all(|column| self.known.get(column) == Some(&Known::Null));
                let within = if has_no_match { &(&own | &self.present(&own)) | except } else { except.clone() };
                let kind = kind.changed(&|input| input, &|value| change(value.clone(), &within));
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
            let is_needed = conditions_of(on).iter().any(|condition| condition.needs(&|column| column == number, &|_| false));
            columns.contains(&number) && (is_needed || !self.is_nullable(number))
        };
        conditions.iter().any(is_absent)
    }

    /// Going by the tables, and not by outer joins.
    fn is_nullable(&self, column: usize) -> bool {
        let input = self.numbering.owner(column);
        if let JoinInput::Table { facts, .. } = &self.inputs[input] { facts.of(column - self.first(input)).nullable } else { false }
    }
}

/// An inner join, which also has the parts of the inner joins in it.
pub fn flat(parts: Vec<JoinTree>, mut conditions: Vec<Expr>) -> JoinTree {
    let mut all = vec![];
    for part in parts {
        match part {
            JoinTree::Inner { parts, on } => {
                all.extend(parts);
                conditions.extend(conditions_of(&on));
            }
            part => all.push(part),
        }
    }
    JoinTree::Inner { parts: all, on: conditions.into_iter().reduce(Expr::and) }
}
