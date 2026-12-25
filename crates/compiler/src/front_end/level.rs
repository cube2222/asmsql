//! A query while its expressions are resolved: where its rows come from, and the subqueries that were joined with them.
//!
//! ```text
//! SELECT x, (SELECT max(y) FROM b WHERE b.k = a.k) FROM a WHERE EXISTS (SELECT * FROM c WHERE c.m = a.m)
//!
//! a  →  a Mark c on c.m = a.m  →  only the rows with a mark  →  ... Left (b, grouped by k) on b.k = a.k
//! ```
//!
//! A subquery adds columns to the rows, such as its value, or whether it has a match. The columns before that keep their numbers, so
//! what was resolved already stays right.

use super::{subqueries::{Context, Values}, tables::{Inputs, inner}};
use crate::{Expr, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, Schema, SubqueryId, Type};
use sqlparser::ast;
use std::cell::{Cell, RefCell};

pub struct Level {
    inputs: RefCell<Inputs>,
    tree: RefCell<JoinTree>,
    /// If the rows are groups, the plan that makes them. Then they are the first input.
    groups: RefCell<Option<Plan>>,
    /// What the subqueries stand for that were joined already.
    joined: RefCell<Vec<(SubqueryId, Expr)>>,
    /// Whether no others can be joined anymore, because the rows were grouped.
    is_closed: Cell<bool>,
    /// How many of the first columns are from a query that has stored them.
    stored: Cell<Option<(usize, usize)>>,
}

impl Level {
    pub fn new(inputs: Inputs, tree: JoinTree) -> Self {
        Level { inputs: inputs.into(), tree: tree.into(), groups: RefCell::default(), joined: RefCell::default(), is_closed: Cell::new(false), stored: Cell::new(None) }
    }

    /// For groups, given the plan that makes them, and the types of their columns.
    pub fn of_groups(plan: Plan, types: impl Iterator<Item = Type>) -> Self {
        let mut inputs = Inputs::default();
        // It gets an origin if it's joined with something.
        let (_, tree) = inputs.add_table(Origin::Joined, unknown_rows(types));
        Level { groups: RefCell::new(Some(plan)), ..Level::new(inputs, tree) }
    }
}

/// Columns without names, about which nothing else is known.
fn unknown_rows(types: impl Iterator<Item = Type>) -> Schema {
    Schema::unknown(types.enumerate().map(|(number, ty)| (number.to_string(), ty)))
}

impl Level {
    /// Only the rows for which this is true.
    pub fn filter(&self, condition: Expr) {
        let tree = self.tree.take();
        self.tree.replace(inner([tree], Some(condition)));
    }

    pub fn close(&self) {
        self.is_closed.set(true);
    }

    pub fn is_closed(&self) -> bool {
        self.is_closed.get()
    }

    /// What a subquery stands for, if it was joined already.
    pub fn known(&self, subquery: SubqueryId) -> Option<Expr> {
        self.joined.borrow().iter().find(|(other, _)| *other == subquery).map(|(_, value)| value.clone())
    }

    pub fn remember(&self, subquery: SubqueryId, value: Expr) {
        self.joined.borrow_mut().push((subquery, value));
    }

    /// For the tables of a subquery, so that their columns get the numbers after these.
    pub fn next_inputs(&self) -> Inputs {
        self.inputs.borrow().after()
    }

    /// Joins the rows with those of a subquery, which got its inputs from [`Self::next_inputs`].
    pub fn join(&self, kind: JoinKind, inputs: Inputs, right: JoinTree, on: Option<Expr>) {
        self.inputs.borrow_mut().append(inputs);
        let left = Box::new(self.tree.take());
        self.tree.replace(JoinTree::Other { kind, left, right: Box::new(right), on });
    }

    /// The same if all that matters is whether there's a match. `kind` gets the number of the input for the column that says so.
    pub fn mark(&self, kind: impl FnOnce(usize) -> JoinKind, inputs: Inputs, right: JoinTree, on: Option<Expr>) -> Expr {
        self.inputs.borrow_mut().append(inputs);
        let (input, columns) = self.inputs.borrow_mut().add(JoinInput::Match);
        let left = Box::new(self.tree.take());
        self.tree.replace(JoinTree::Other { kind: kind(input), left, right: Box::new(right), on });
        Expr::column(columns.start, Type::Boolean)
    }

    /// A column that says whether there's a row of a table that was joined.
    pub fn presence(&self, tree: &JoinTree) -> Expr {
        self.inputs.borrow_mut().presence(tree)
    }

    pub fn into_parts(self) -> (Inputs, JoinTree) {
        (self.inputs.into_inner(), self.tree.into_inner())
    }

    /// The plan for the rows. Nothing is left here after that.
    pub fn plan(&self, context: &Context) -> Plan {
        let (mut inputs, tree) = (self.inputs.take(), self.tree.take());
        if let Some(groups) = self.groups.take() {
            if inputs.len() == 1 {
                // Nothing was joined with them.
                let condition = if let JoinTree::Inner { on, .. } = tree { on } else { None };
                return groups.filtered(condition);
            }
            inputs.set_origin(|types| Origin::Query(context.add(Query::of_all(groups, types))));
        }
        inputs.into_plan(tree)
    }

    /// Makes sure that the rows are stored, so that several queries can read them. Returns the number of the query for them, and how many
    /// columns it has. These keep their numbers.
    fn store(&self, context: &Context, needed: usize) -> (usize, usize) {
        if let Some((query, columns)) = self.stored.get().filter(|(_, columns)| needed < *columns) {
            return (query, columns);
        }
        let (first, types) = { let inputs = self.inputs.borrow(); (inputs.first(), inputs.types()) };
        let plan = self.plan(context);
        let query = context.add(Query::of_all(plan, &types));
        let mut inputs = Inputs::starting_at(first);
        let (_, tree) = inputs.add_table(Origin::Query(query), unknown_rows(types.iter().copied()));
        self.inputs.replace(inputs);
        self.tree.replace(tree);
        self.stored.set(Some((query, first.1 + types.len())));
        (query, first.1 + types.len())
    }
}

impl Level {
    /// The different values that the rows have for some names. Also returns what the columns of the result are here.
    pub fn values(&self, context: &Context, names: Vec<(ast::Expr, Expr)>) -> (Values, Vec<Expr>) {
        let mut exprs: Vec<Expr> = vec![];
        let mut number = |expr: Expr| exprs.iter().position(|other| *other == expr).unwrap_or_else(|| {
            exprs.push(expr);
            exprs.len() - 1
        });
        let names: Vec<(ast::Expr, usize)> = names.into_iter().map(|(name, expr)| (name, number(expr))).collect();
        let needed = exprs.iter().flat_map(|expr| expr.column_numbers()).max().unwrap_or(0);
        let first = self.inputs.borrow().first().1;
        let (query, _) = self.store(context, needed);
        let types: Vec<Type> = exprs.iter().map(|expr| expr.ty).collect();
        let keys = exprs.iter().map(|expr| expr.map_columns(&|column| column - first)).collect();
        let rows = Plan::Scan { origin: Origin::Query(query), schema: context.schema_of(query) };
        let query = context.add(Query::of_all(Plan::Aggregate { input: Box::new(rows), keys, aggregates: vec![] }, &types));
        (Values { query, types, names }, exprs)
    }
}

impl Query {
    /// All columns of a plan that doesn't choose them yet.
    fn of_all(input: Plan, types: &[Type]) -> Query {
        let columns = types.iter().enumerate().map(|(number, ty)| Expr::column(number, *ty)).collect();
        let names = (0..types.len()).map(|number| number.to_string()).collect();
        Query::new(Plan::Project { input: Box::new(input), columns }, names)
    }
}
