//! Puts a table between others that only a subquery connects:
//!
//! ```text
//! SELECT ... FROM suppliers AS s JOIN orders AS o ON o.id IN (SELECT i.order_id FROM items AS i WHERE i.supplier = s.id)
//!
//! before: all pairs of s and o  →  those with a match in i
//! after:  s JOIN (SELECT DISTINCT i.supplier, i.order_id FROM items AS i) AS t ON t.supplier = s.id JOIN o ON o.id = t.order_id
//! ```
//!
//! From then on, it's a join like any other: a small table can filter the new one before its rows are grouped, and the order of the joins goes by what's left. Nothing comes more
//! often than before, because each row of the others has at most one match in there: all of its columns have to be the same as something.
//!
//! - **If the subquery has more conditions about both,** such as `i.price > o.total / 2`, the new table has too many pairs. Then it's one more join, and the rows that are left still
//!   look for a match as before.
//! - **It's only for conditions that have to be true.** For `NOT EXISTS`, nearly all pairs are a part of the result, so they have to be made anyway.
//! - **`LEFT JOIN` needs nothing else,** because the front end makes a query for the pairs that pass its condition, with an inner join.

use super::{Connections, equal_sides, split::{Split, is_possible}, tree::flat};
use crate::{
    Bounds, Column, Comparison, Estimate, Expr, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Query,
    optimizer::{Linking, Planner, outer_first::PART},
    plan::{Kept, Numbering, conditions_of},
};
use std::collections::{BTreeMap, BTreeSet};

/// About how many nanoseconds of a thread it takes to look for the match of a pair, and what each row of the subquery takes more if they are grouped.
const PAIR: f64 = 5.0;
const ROW: f64 = 10.0;

impl Planner<'_> {
    pub(in crate::optimizer) fn join_between(&mut self, number: usize) -> bool {
        let (plan, state) = (&self.program.queries[number].plan, &self.states[number]);
        // Nothing has changed since the last time, or it was done already.
        let (Plan::Join { inputs, tree }, None, false) = (plan.source(), &state.connections, state.has_between) else { return false };
        // If the rows have an order, the others have at most one match for each of them, so there aren't many pairs. And the last round of a recursion can't be read by another query.
        let is_fixed = |input: &JoinInput| matches!(input, JoinInput::Table { keeps_order: true, .. } | JoinInput::Table { origin: Origin::LastRound(_), .. });
        if inputs.iter().any(is_fixed) {
            return false;
        }
        let (split, tree) = Split::new(inputs, tree);
        if !tree.has_semi() {
            return false;
        }
        let rows = plan.numbers_of_tables().into_iter().zip(plan.tables()).map(|(input, (origin, facts))| (input, self.rows_of(origin, facts).max(1) as f64)).collect();
        let mut between = Between { inputs: inputs.clone(), rows, added: vec![], first: self.program.queries.len(), is_always: self.options.between == Linking::Always };
        let new = between.changed(&tree);
        let Between { inputs: new_inputs, added, .. } = between;
        // Usually, it wasn't possible before: such a join needs the pairs as a table.
        if added.is_empty() || is_possible(inputs, &tree) && !is_possible(&new_inputs, &new) {
            return false;
        }
        let inputs = new_inputs;
        let numbering = Numbering::new(&inputs);
        let left = new.needed(&inputs, &numbering);
        let kept = Kept::new(&inputs, numbering, |input| left.contains(&input));
        let column = |number: usize| kept.column(number).expect("nobody needs the others");
        let tables = Plan::Join { inputs: kept.inputs.clone(), tree: new.renumbered(&|input| kept.input(input).expect("it's in the tree"), &column) };
        // Conditions may have decided about some columns.
        let plan = plan.over_tables(tables, &|expr| expr.with_columns(&|column| split.column(column)).map_columns(&column));
        for plan in added {
            let names = (0..Query::new(plan.clone(), vec![]).columns().len()).map(|number| number.to_string()).collect();
            self.add(Query::new(plan, names));
        }
        self.set_plan(number, plan);
        self.states[number].has_between = true;
        true
    }
}

/// The inputs of a join, while others are added.
struct Between {
    inputs: Vec<JoinInput>,
    /// How many rows the tables have, by the numbers of the inputs.
    rows: BTreeMap<usize, f64>,
    /// The queries of the new ones. The first one has this number.
    added: Vec<Plan>,
    first: usize,
    is_always: bool,
}

/// What a new table has to do with the others.
struct Added {
    input: usize,
    /// What has to be the same in both, and conditions that are only about the others.
    conditions: Vec<Expr>,
    /// The columns of the others that it needs.
    needed: BTreeSet<usize>,
    /// Whether that's everything that the subquery asks for.
    is_complete: bool,
}

impl Between {
    /// About how many rows a part of the joins has. That's without any filters, because nobody knows how many rows these leave, and all pairs may not even fit into memory. `None` if
    /// it isn't known how its tables are connected.
    fn size_of(&self, tree: &JoinTree) -> Option<f64> {
        let numbering = Numbering::new(&self.inputs);
        let own = tree.needed(&self.inputs, &numbering);
        let kept = Kept::new(&self.inputs, numbering, |input| own.contains(&input));
        let own_tree = tree.renumbered(&|input| kept.input(input).expect("it's in the tree"), &|column| kept.column(column).expect("it's from one of these"));
        let (mut split, own_tree) = Split::new(&kept.inputs, &own_tree);
        let keys = split.run(&own_tree).ok()?;
        let Connections { tables, keys, .. } = split.connections(keys);
        // Others only say whether there's a match.
        let only_matched = tree.only_matched();
        let inputs: Vec<usize> = kept.numbers.iter().copied().filter(|input| matches!(self.inputs[*input], JoinInput::Table { .. })).collect();
        let is_counted = |table: usize| !only_matched.contains(&inputs[table]);
        let different = |(table, value): (&usize, &Expr)| {
            let bounds = value.bounds(&|column| tables[*table].facts.of(column));
            is_counted(*table).then(|| (bounds.max as f64 - bounds.min as f64 + 1.0).clamp(1.0, self.rows[&inputs[*table]]))
        };
        // If a key has more different values in one table than in another one, that's how many of them have a match.
        let fewer = keys.iter().map(|key| {
            let values: Vec<f64> = key.of.iter().filter_map(different).collect();
            values.iter().copied().fold(1.0, f64::max).powi(values.len().saturating_sub(1) as i32)
        });
        let all = (0..inputs.len()).filter(|table| is_counted(*table)).map(|table| self.rows[&inputs[table]]).product::<f64>();
        Some(all / fewer.product::<f64>())
    }

    fn changed(&mut self, tree: &JoinTree) -> JoinTree {
        match tree {
            JoinTree::Table(_) => tree.clone(),
            JoinTree::Inner { parts, on } => {
                let before = self.added.len();
                let parts: Vec<JoinTree> = parts.iter().map(|part| self.changed(part)).collect();
                if self.added.len() > before { flat(parts, conditions_of(on)) } else { tree.clone() }
            }
            JoinTree::Other { kind, left, right, on } => {
                let [new_left, new_right] = [left, right].map(|side| self.changed(side));
                let added = if *kind == JoinKind::Semi { self.add(&new_left, &new_right, on) } else { None };
                let with = |left: JoinTree| JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: Box::new(new_right), on: on.clone() };
                let Some(Added { input, conditions, needed, is_complete }) = added else { return with(new_left) };
                let left = new_left.with_table(input, conditions, &needed, &Numbering::new(&self.inputs));
                if is_complete { left } else { with(left) }
            }
        }
    }

    /// Adds a table for a semi join, if its keys are about several tables of the left side, and if that's better.
    fn add(&mut self, left: &JoinTree, right: &JoinTree, on: &Option<Expr>) -> Option<Added> {
        let numbering = Numbering::new(&self.inputs);
        let conditions = conditions_of(on);
        // All rows of the subquery are needed now, and not only those that have a match. So nothing may fail for them.
        if right.exprs().into_iter().chain(&conditions).any(Expr::is_fallible) {
            return None;
        }
        let own_inputs = right.needed(&self.inputs, &numbering);
        let own: BTreeSet<usize> = own_inputs.iter().flat_map(|input| numbering.columns_of(*input)).collect();
        let (mut keys, mut filter, mut others, mut is_complete): (Vec<[Expr; 2]>, Vec<Expr>, Vec<Expr>, bool) = (vec![], vec![], vec![], true);
        for condition in conditions {
            let columns = condition.column_numbers();
            let is_key = |[outer, inner]: &[Expr; 2]| {
                let (outer, inner) = (outer.column_numbers(), inner.column_numbers());
                !outer.is_empty() && !inner.is_empty() && outer.is_disjoint(&own) && inner.is_subset(&own)
            };
            if columns.is_subset(&own) {
                filter.push(condition);
            } else if columns.is_disjoint(&own) {
                others.push(condition);
            } else if let Some(key) = equal_sides(&condition).into_iter().flat_map(|[a, b]| [[a.clone(), b.clone()], [b, a]]).find(is_key) {
                keys.push(key);
            } else {
                is_complete = false;
            }
        }
        let needed: BTreeSet<usize> = keys.iter().flat_map(|[outer, _]| outer.column_numbers()).collect();
        let tables: BTreeSet<usize> = needed.iter().map(|column| numbering.owner(*column)).collect();
        if tables.len() < 2 || tables.iter().any(|input| !matches!(self.inputs[*input], JoinInput::Table { .. })) {
            return None;
        }
        let rows = right.tables().iter().map(|table| self.rows[table]).fold(1.0, f64::max);
        let is_worth_it = || self.size_of(left).is_some_and(|pairs| pairs * PAIR > rows * ROW + PART as f64);
        if !self.is_always && !is_worth_it() {
            return None;
        }

        // The same value can have to be the same as several others.
        let mut values: Vec<Expr> = vec![];
        let (input, first) = numbering.end();
        let same = keys.into_iter().map(|[outer, value]| {
            let at = values.iter().position(|other| *other == value).unwrap_or_else(|| {
                values.push(value.clone());
                values.len() - 1
            });
            let compare = if outer.ty.is_text() { Expr::compare_texts } else { Expr::compare };
            compare(Comparison::Eq, outer, Expr::column(first + at, value.ty))
        });
        let conditions = same.collect::<Vec<Expr>>().into_iter().chain(others).collect();
        let within = Kept::new(&self.inputs, numbering.clone(), |input| own_inputs.contains(&input));
        let column = |number: usize| within.column(number).expect("it's from the subquery");
        let filtered = filter.into_iter().fold(right.clone(), JoinTree::filtered);
        let tables = Plan::joined(within.inputs.clone(), filtered.renumbered(&|input| within.input(input).expect("it's in the subquery"), &column));
        let keys: Vec<Expr> = values.iter().map(|value| value.map_columns(&column)).collect();
        let columns = keys.iter().enumerate().map(|(number, key)| Expr::column(number, key.ty)).collect();
        self.added.push(Plan::Project { input: Box::new(Plan::Aggregate { input: Box::new(tables), keys, sets: vec![], aggregates: vec![] }), columns });
        let bounds = |value: &Expr| value.bounds(&|column| {
            let owner = numbering.owner(column);
            if let JoinInput::Table { facts, .. } = &self.inputs[owner] { Bounds { nullable: true, ..facts.of(column - numbering.columns_of(owner).start) } } else { Bounds::ANY }
        });
        let columns = values.iter().map(|value| Column::new(value.ty, bounds(value))).collect();
        let facts = Facts { most_rows: u32::MAX as usize, estimated_rows: Estimate(rows as usize), columns };
        self.rows.insert(input, rows);
        self.inputs.push(JoinInput::Table { origin: Origin::Query(self.first + self.added.len() - 1), facts, keeps_order: false });
        Some(Added { input, conditions, needed, is_complete })
    }
}

impl JoinTree {
    fn has_semi(&self) -> bool {
        match self {
            JoinTree::Table(_) => false,
            JoinTree::Inner { parts, .. } => parts.iter().any(JoinTree::has_semi),
            JoinTree::Other { kind, left, right, .. } => *kind == JoinKind::Semi || left.has_semi() || right.has_semi(),
        }
    }

    /// Joins a table as early as possible, so where all columns are that its conditions need.
    fn with_table(self, table: usize, conditions: Vec<Expr>, needed: &BTreeSet<usize>, numbering: &Numbering) -> JoinTree {
        match self {
            JoinTree::Other { kind, left, right, on } if !kind.keeps_right() && left.tables().into_iter().flat_map(|input| numbering.columns_of(input)).collect::<BTreeSet<_>>().is_superset(needed) => {
                JoinTree::Other { kind, left: Box::new(left.with_table(table, conditions, needed, numbering)), right, on }
            }
            tree => flat(vec![tree, JoinTree::Table(table)], conditions),
        }
    }
}
