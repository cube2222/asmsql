//! Several groupings of the same rows, see [`Plan::Aggregate`](crate::Plan::Aggregate). The rows are only grouped once, by all keys. Every
//! other set of keys gets its groups by merging those of one that has all of its keys:
//!
//! ```text
//! ROLLUP (a, b)      rows → by a and b → by a → by nothing
//!
//! CUBE (a, b)        rows → by a and b ─┬→ by a → by nothing
//!                                       └→ by b
//! ```

use super::{Query, output};
use crate::{Bounds, Column, Expr, ExprKind, Facts, KeySet, plan::missing_keys, plan::rows_of_all};
use std::cmp::Reverse;

/// One of the groupings.
pub struct Node {
    pub keys: KeySet,
    /// The one before it that its groups are made from. `None` for the first one, which has all keys.
    pub from: Option<usize>,
    /// How often its groups are in the result. The first one can be there only for the others.
    pub copies: usize,
}

/// Makes the groupings for some sets of these keys. If there are none, it's just the one with all keys.
pub fn tree(keys: &[Expr], sets: &[KeySet], facts: &Facts) -> Vec<Node> {
    let all: KeySet = (0..keys.len()).collect();
    if sets.is_empty() {
        return vec![Node { keys: all, from: None, copies: 1 }];
    }
    let mut different = vec![all];
    for set in sets {
        if !different.contains(set) {
            different.push(set.clone());
        }
    }
    different.sort_by_key(|set| Reverse(set.len()));
    // About how many groups there can be at most, as a logarithm. That's all that's known before they are there.
    let most = (facts.estimated_rows.0.max(1) as f64).ln();
    let values = |key: &Expr| {
        let Bounds { min, max, .. } = key.clone().ordered().bounds_in(facts);
        if key.ty.is_text() { most } else { (max as f64 - min as f64 + 1.0).ln().min(most) }
    };
    let values: Vec<f64> = keys.iter().map(values).collect();
    let size = |set: &KeySet| set.iter().map(|key| values[*key]).sum::<f64>().min(most);
    let from = |number: usize| {
        let larger = different[..number].iter().enumerate().filter(|(_, other)| other.is_superset(&different[number]));
        larger.min_by(|(_, a), (_, b)| size(a).total_cmp(&size(b)).then(a.len().cmp(&b.len()))).map(|(from, _)| from)
    };
    let node = |number: usize| Node { keys: different[number].clone(), from: from(number), copies: sets.iter().filter(|set| **set == different[number]).count() };
    (0..different.len()).map(node).collect()
}

/// The groups of a query with several sets, as seen from one of its groupings.
pub struct View {
    /// What the columns of the query are in this grouping: a column of its own, null for a key that it doesn't have, or a constant.
    pub columns: Vec<Expr>,
    /// What's known about the columns of the query, in the groups of all sets together.
    pub facts: Facts,
    /// Which groups pass, in terms of the query's columns.
    pub having: Option<Expr>,
}

impl Query {
    /// The grouping by just these of its keys, and how to see it as a part of all.
    pub fn only(&self, set: &KeySet) -> (Query, Vec<Expr>) {
        let key = |(number, key): (usize, &Expr)| set.iter().position(|other| *other == number).map_or(Expr::null(key.ty), |position| Expr::column(position, key.ty));
        let aggregates = self.aggregates.iter().enumerate().map(|(number, aggregate)| Expr::column(set.len() + number, aggregate.ty()));
        // Without several sets, there's no column for that.
        let missing = (!self.sets.is_empty()).then(|| missing_keys(self.keys.len(), set));
        let columns: Vec<Expr> = self.keys.iter().enumerate().map(key).chain(missing).chain(aggregates).collect();
        let query = Query {
            keys: set.iter().map(|number| self.keys[*number].clone()).collect(),
            sets: vec![],
            aggregates: self.aggregates.clone(),
            having: self.having.as_ref().map(|having| having.with_columns(&|number| columns[number].clone())),
        };
        (query, columns)
    }

    /// What's known about the groups of all sets together, given the same about the rows that are grouped.
    pub fn facts_of_sets(&self, facts: &Facts) -> Facts {
        let of_sets: Vec<(Facts, Vec<Expr>)> = self.sets.iter().map(|set| self.only(set)).map(|(query, columns)| (output::facts(&query, facts), columns)).collect();
        let column = |number: usize| {
            // Where a key is missing, there are no values.
            let known = of_sets.iter().filter(|(_, columns)| columns[number].kind != ExprKind::Null).map(|(own, columns)| match columns[number].kind {
                ExprKind::Column(column) => own.of(column),
                _ => columns[number].bounds_in(own),
            });
            let known: Vec<Bounds> = known.collect();
            let nullable = known.len() < of_sets.len() || known.iter().any(|bounds| bounds.nullable);
            let values = known.into_iter().reduce(|a, b| Bounds::new(a.min.min(b.min), a.max.max(b.max)));
            Column { ty: of_sets[0].1[number].ty, bounds: Bounds { nullable, ..values.unwrap_or(Bounds::NULL) } }
        };
        let (most_rows, estimated_rows) = rows_of_all(of_sets.iter().map(|(facts, _)| facts), usize::saturating_add);
        Facts { most_rows, estimated_rows, columns: (0..of_sets[0].1.len()).map(column).collect() }
    }
}
