//! Splits the conditions of a query with joins.

use super::{JoinKey, JoinTable, Joins};
use crate::{Column, Comparison, Error, Expr, ExprKind, Pipelines, Plan, Result, Schema};
use std::collections::{BTreeMap, BTreeSet};

/// Expressions that have to be the same, each with its table.
type Same = Vec<(usize, Expr)>;

impl Joins {
    /// `None` if there's only one table. For the mask, see [`Pipelines::new`].
    pub fn new(plan: &Plan, hash_mask: u32) -> Result<Option<Joins>> {
        let Plan::Join { tables } = plan.source() else { return Ok(None) };
        let mut first = 0;
        let table = |schema: &Schema| {
            let table = JoinTable { schema: schema.clone(), first, filter: vec![] };
            first += schema.columns.len();
            table
        };
        let mut split = Split { tables: tables.iter().map(table).collect(), same: vec![], others: vec![] };
        let mut rest = plan.clone();
        let predicate = take_filter(&mut rest);
        let conditions: Vec<Expr> = predicate.iter().flat_map(|predicate| predicate.conjuncts()).flat_map(without_common).collect();
        conditions.iter().for_each(|condition| split.add(condition));
        split.finish(&conditions, rest, hash_mask).map(Some)
    }

    /// The table that has a column, given its number among those of all tables.
    pub fn owner(&self, column: usize) -> usize {
        owner(&self.tables, column)
    }

    /// An expression with columns of just this table, for the columns of all tables.
    pub(crate) fn among_all(&self, table: usize, expr: &Expr) -> Expr {
        expr.map_columns(&|column| column + self.tables[table].first)
    }

    /// The columns of all tables, as far as they are known without the others.
    pub(crate) fn schema(&self) -> Schema {
        schema(&self.tables)
    }

    /// The query after all joins, where the rows still have to pass some more conditions.
    pub(crate) fn plan_over(&self, schema: Schema, conditions: Vec<Expr>) -> Plan {
        plan_over(&self.rest, schema, self.others.iter().cloned().chain(conditions))
    }

    /// Whether some tables belong together without any others.
    pub(super) fn are_connected(&self, tables: &[usize]) -> bool {
        are_connected(&self.keys, tables)
    }
}

fn owner(tables: &[JoinTable], column: usize) -> usize {
    tables.partition_point(|table| table.first <= column) - 1
}

fn schema(tables: &[JoinTable]) -> Schema {
    let most = |rows: fn(&Schema) -> usize| tables.iter().map(|table| rows(&table.schema)).max().expect("there are tables");
    let columns: Vec<Column> = tables.iter().flat_map(|table| table.schema.columns.iter().cloned()).collect();
    Schema { most_rows: most(|schema| schema.most_rows), estimated_rows: most(|schema| schema.estimated_rows), columns, unsupported: vec![] }
}

fn plan_over(rest: &Plan, schema: Schema, conditions: impl Iterator<Item = Expr>) -> Plan {
    let mut plan = rest.clone();
    *plan.source_mut() = Plan::Scan { schema }.filtered(conditions.reduce(Expr::and));
    plan
}

/// Going from table to table by the keys that they share.
fn are_connected(keys: &[JoinKey], tables: &[usize]) -> bool {
    let mut reached = BTreeSet::from_iter(tables.first().copied());
    loop {
        let before = reached.len();
        for key in keys.iter().filter(|key| reached.iter().any(|table| key.of.contains_key(table))).collect::<Vec<_>>() {
            reached.extend(tables.iter().filter(|table| key.of.contains_key(table)));
        }
        if reached.len() == before {
            return before == tables.len();
        }
    }
}

/// Takes the filter that comes right after the joins out of the plan.
fn take_filter(plan: &mut Plan) -> Option<Expr> {
    match plan {
        Plan::Filter { input, .. } if matches!(**input, Plan::Join { .. }) => {
            let source = std::mem::replace(&mut **input, Plan::Join { tables: vec![] });
            let Plan::Filter { predicate, .. } = std::mem::replace(plan, source) else { unreachable!("it was one just now") };
            Some(predicate)
        }
        Plan::Scan { .. } | Plan::Join { .. } => None,
        Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => take_filter(input),
    }
}

/// Takes what all sides of an `OR` have in common out of it. Without that, `a.x = b.x AND a.y > 5 OR a.x = b.x AND b.y > 7` would only
/// be known after the join.
fn without_common(condition: &Expr) -> Vec<Expr> {
    let sides: Vec<Vec<&Expr>> = condition.disjuncts().into_iter().map(|side| side.conjuncts()).collect();
    let is_common = |expr: &&&Expr| !expr.is_fallible() && sides[1..].iter().all(|side| side.contains(*expr));
    let common: Vec<&Expr> = sides[0].iter().filter(is_common).copied().collect();
    if sides.len() == 1 || common.is_empty() {
        return vec![condition.clone()];
    }
    // If nothing is left of one of them, it's true wherever the others are.
    let rest = |side: &Vec<&Expr>| side.iter().filter(|expr| !common.contains(expr)).map(|expr| (*expr).clone()).reduce(Expr::and);
    let rest = sides.iter().map(rest).collect::<Option<Vec<Expr>>>().and_then(|sides| sides.into_iter().reduce(Expr::or));
    common.into_iter().cloned().chain(rest).collect()
}

/// What was found so far.
struct Split {
    tables: Vec<JoinTable>,
    /// Each of these becomes a key.
    same: Vec<Same>,
    others: Vec<Expr>,
}

impl Split {
    /// The tables that an expression is about.
    fn tables_of(&self, expr: &Expr) -> Vec<usize> {
        let tables: BTreeSet<usize> = expr.column_numbers().into_iter().map(|column| owner(&self.tables, column)).collect();
        tables.into_iter().collect()
    }

    /// The same expression, for the columns of just this table.
    fn within(&self, table: usize, expr: &Expr) -> Expr {
        expr.map_columns(&|column| column - self.tables[table].first)
    }

    fn add(&mut self, condition: &Expr) {
        if condition.is_fallible() {
            // Only rows that have a match everywhere may cause an error.
            return self.others.push(condition.clone());
        }
        match self.tables_of(condition)[..] {
            // It's the same for all rows.
            [] => self.tables.iter_mut().for_each(|table| table.filter.push(condition.clone())),
            [table] => {
                let condition = self.within(table, condition);
                self.tables[table].filter.push(condition);
            }
            _ => match self.equality(condition) {
                Some(sides) => merge(&mut self.same, sides),
                None => self.others.push(condition.clone()),
            },
        }
    }

    /// The two sides, if each of them is about another table.
    fn equality(&self, condition: &Expr) -> Option<[(usize, Expr); 2]> {
        let ExprKind::Compare { op: Comparison::Eq, left, right } = &condition.kind else { return None };
        let side = |side: &Expr| if let [table] = self.tables_of(side)[..] { Some((table, self.within(table, side))) } else { None };
        Some([side(left)?, side(right)?])
    }

    fn finish(mut self, conditions: &[Expr], rest: Plan, hash_mask: u32) -> Result<Joins> {
        let mut keys = vec![];
        for all in std::mem::take(&mut self.same) {
            let mut of = BTreeMap::<usize, Expr>::new();
            for (table, expr) in all {
                match of.get(&table) {
                    // One of them is enough for the key, but they have to be the same as well.
                    Some(first) => self.tables[table].filter.push(Expr::compare(Comparison::Eq, first.clone(), expr)),
                    None => _ = of.insert(table, expr),
                }
            }
            keys.push(JoinKey { of });
        }
        if !are_connected(&keys, &(0..self.tables.len()).collect::<Vec<_>>()) {
            return Err(self.not_connected(conditions));
        }
        // Knowing more about the columns later can only mean that fewer of them are needed.
        let without_rows = Pipelines::new(&plan_over(&rest, schema(&self.tables), self.others.iter().cloned()), hash_mask)?;
        let needed = without_rows.scan.columns.iter().map(|column| column.number).collect();
        Ok(Joins { tables: self.tables, keys, others: self.others, rest, without_rows, needed })
    }

    fn not_connected(&self, conditions: &[Expr]) -> Error {
        // Converting one of the sides can fail, for example if it's a large number that needs more digits after the point.
        let types = |condition: &Expr| {
            let ExprKind::Compare { op: Comparison::Eq, left, right } = &condition.kind else { return None };
            let [left, right] = [left, right].map(|side| side.columns().first().map(|column| column.ty));
            (self.tables_of(condition).len() == 2 && condition.is_fallible()).then_some((left?, right?))
        };
        Error::Unsupported(match conditions.iter().find_map(types) {
            Some((left, right)) => format!("joining {left} with {right}, or something that is calculated from them"),
            None => "joining tables without a condition that something in one of them equals something in another one".into(),
        })
    }
}

/// Adds two expressions that have to be the same, together with everything that has to be the same as one of them.
fn merge(all: &mut Vec<Same>, sides: [(usize, Expr); 2]) {
    let mut merged: Same = all.extract_if(.., |same| sides.iter().any(|side| same.contains(side))).flatten().collect();
    for side in sides {
        if !merged.contains(&side) {
            merged.push(side);
        }
    }
    all.push(merged);
}
