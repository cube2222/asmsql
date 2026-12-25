//! Splits the conditions of a query with joins.

use super::{JoinKey, JoinTable, Joins, implied::{for_some_tables, for_the_same, without_common}};
use crate::{Column, Comparison, Error, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Origin, Pipelines, Plan, Result, Schema};
use std::collections::{BTreeMap, BTreeSet};

/// Expressions that have to be the same, each with its table.
type Same = Vec<(usize, Expr)>;

impl Joins {
    /// `None` if there's only one table. For the mask, see [`Pipelines::new`].
    pub fn new(plan: &Plan, hash_mask: u32) -> Result<Option<Joins>> {
        let Plan::Join { inputs, tree } = plan.source() else { return Ok(None) };
        let mut first = 0;
        let table = |input: &JoinInput| {
            let JoinInput::Table { schema, .. } = input else { return Err(Error::Unsupported("whether an outer join has found a match".into())) };
            let table = JoinTable { schema: schema.clone(), first, filter: vec![] };
            first += input.width();
            Ok(table)
        };
        let mut split = Split { tables: inputs.iter().map(table).collect::<Result<_>>()?, same: vec![], others: vec![] };
        let conditions = conditions(tree)?;
        conditions.iter().for_each(|condition| split.add(condition));
        split.finish(&conditions, plan.clone(), hash_mask).map(Some)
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

    /// The query after all joins, where the rows still have to pass some conditions.
    pub(crate) fn plan_over(&self, schema: Schema, conditions: Vec<Expr>) -> Plan {
        plan_over(&self.rest, schema, conditions.into_iter())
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
    *plan.source_mut() = Plan::Scan { origin: Origin::Joined, schema }.filtered(conditions.reduce(Expr::and));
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

/// All conditions of inner joins.
fn conditions(tree: &JoinTree) -> Result<Vec<Expr>> {
    let of = |on: &Option<Expr>| on.iter().flat_map(|on| on.conjuncts()).flat_map(without_common).collect::<Vec<_>>();
    match tree {
        JoinTree::Table(_) => Ok(vec![]),
        JoinTree::Inner { parts, on } => Ok([parts.iter().map(conditions).collect::<Result<Vec<_>>>()?.concat(), of(on)].concat()),
        JoinTree::Other { kind, .. } => {
            let name = match kind {
                JoinKind::Left => "`LEFT JOIN` and `RIGHT JOIN`",
                JoinKind::Full => "`FULL JOIN`",
                JoinKind::Single => "a join with at most one match for each row",
                JoinKind::Semi => "`SEMI JOIN`",
                JoinKind::Anti => "`ANTI JOIN`",
                JoinKind::Mark(_) | JoinKind::In(..) => "whether a row has a match in a join, as a value",
            };
            Err(Error::Unsupported(name.into()))
        }
    }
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
                None => {
                    for table in self.tables_of(condition) {
                        if let Some(implied) = for_some_tables(condition, &|part| self.tables_of(part) == [table]) {
                            let implied = self.within(table, &implied);
                            self.tables[table].filter.push(implied);
                        }
                    }
                    self.others.push(condition.clone());
                }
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
        self.share_filters(&keys);
        if !are_connected(&keys, &(0..self.tables.len()).collect::<Vec<_>>()) {
            return Err(self.not_connected(conditions));
        }
        let without_rows = Pipelines::new(&plan_over(&rest, schema(&self.tables), self.others.iter().cloned()), hash_mask)?;
        // Knowing more about the columns later can only mean that fewer of them are needed. Conditions may be checked before the end.
        let columns = |pipelines: &Pipelines| pipelines.scan.columns.iter().map(|column| column.number).collect();
        let at_the_end = || self.others.iter().filter(|condition| condition.is_fallible());
        let needed = if at_the_end().count() == self.others.len() {
            columns(&without_rows)
        } else {
            columns(&Pipelines::new(&plan_over(&rest, schema(&self.tables), at_the_end().cloned()), hash_mask)?)
        };
        Ok(Joins { tables: self.tables, keys, others: self.others, rest, without_rows, needed })
    }

    /// If a key has to be in some range or list in one table, it does in the others as well.
    fn share_filters(&mut self, keys: &[JoinKey]) {
        let known: Vec<Vec<Expr>> = self.tables.iter().map(|table| table.filter.clone()).collect();
        for JoinKey { of } in keys {
            for (from, value) in of {
                for (to, other) in of.iter().filter(|(to, _)| *to != from) {
                    let shared = known[*from].iter().filter_map(|condition| for_the_same(condition, value, other));
                    for condition in shared.collect::<Vec<_>>() {
                        if !self.tables[*to].filter.contains(&condition) {
                            self.tables[*to].filter.push(condition);
                        }
                    }
                }
            }
        }
    }

    fn not_connected(&self, conditions: &[Expr]) -> Error {
        // For example, a large number may not have room for more digits after the point, and `a.x + 1` may not fit.
        let types = |condition: &Expr| {
            let ExprKind::Compare { op: Comparison::Eq, left, right } = &condition.kind else { return None };
            let [left, right] = [left, right].map(|side| side.columns().first().map(|column| column.ty));
            (self.tables_of(condition).len() == 2 && condition.is_fallible()).then_some((left?, right?))
        };
        Error::Unsupported(match conditions.iter().find_map(types) {
            Some((left, right)) => format!("joining {left} with {right}, where a calculation or a conversion can fail"),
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
