//! Subqueries that become a query of their own, and the names that they can use from the queries around them.

use super::{Clauses, expression::Scope, unsupported};
use crate::{Column, Expr, ExprKind, First, Known, Origin, Plan, Query, Result, Schema, SubqueryId, Type, Wanted};
use sqlparser::{
    ast::{self, SetExpr},
    tokenizer::Location,
};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

/// What all queries of a statement have in common while they are resolved.
pub struct Context<'a> {
    /// The tables of the statement.
    names: &'a [String],
    schemas: &'a [Schema],
    known: &'a Known,
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    queries: Vec<Query>,
    first: Vec<First>,
    /// The queries for names from `WITH`.
    named: HashMap<SubqueryId, usize>,
    looks: HashMap<SubqueryId, Rc<Look>>,
    /// Whether a subquery is just looked at, so that everything that's made for it goes away again.
    is_looking: bool,
}

/// What a subquery is like from outside.
struct Look {
    /// The names that it uses from the queries around it.
    outer: Vec<ast::Expr>,
    /// The types of its columns.
    types: Vec<Type>,
}

/// Goes by the place of the first `SELECT`, which stays the same if a part of the statement is copied.
pub fn id(query: &ast::Query) -> SubqueryId {
    let mut body = &*query.body;
    loop {
        body = match body {
            SetExpr::Select(select) => {
                let Location { line, column } = select.select_token.0.span.start;
                return (line as usize, column as usize);
            }
            SetExpr::SetOperation { left, .. } => left,
            SetExpr::Query(query) => &query.body,
            // Those in `FROM` stay as they are, and all others were turned into a `SELECT`.
            _ => return (0, 0),
        };
    }
}

/// What a query can use apart from its own tables.
#[derive(Clone, Copy)]
pub struct Around<'a> {
    pub context: &'a Context<'a>,
    /// The subqueries from `WITH`.
    pub named: &'a [&'a ast::Cte],
    pub outer: Option<&'a dyn Outer>,
}

/// The query around a subquery.
pub trait Outer {
    /// What a name means there.
    fn column(&self, name: &ast::Expr) -> Result<Expr>;
}

/// Remembers which names a subquery uses.
struct Recorder<'s, 'a> {
    scope: RefCell<&'s mut dyn Scope<'a>>,
    used: RefCell<Vec<ast::Expr>>,
}

impl Outer for Recorder<'_, '_> {
    fn column(&self, name: &ast::Expr) -> Result<Expr> {
        let column = self.scope.borrow_mut().column(name)?.expect("it's a name");
        let mut used = self.used.borrow_mut();
        if !used.contains(name) {
            used.push(name.clone());
        }
        Ok(Expr::unknown(column.ty))
    }
}

impl<'a> Context<'a> {
    pub fn new(names: &'a [String], schemas: &'a [Schema], known: &'a Known) -> Self {
        Context { names, schemas, known, state: RefCell::default() }
    }

    /// All queries that were made, and those that have to run first.
    pub fn into_queries(self) -> (Vec<Query>, Vec<First>) {
        let State { queries, first, .. } = self.state.into_inner();
        (queries, first)
    }

    pub fn table(&self, name: &str) -> (Origin, &'a Schema) {
        let number = self.names.iter().position(|other| other == name).expect("all tables of the statement were found before");
        (Origin::Table(number), &self.schemas[number])
    }

    pub fn add(&self, query: Query) -> usize {
        let queries = &mut self.state.borrow_mut().queries;
        queries.push(query);
        queries.len() - 1
    }

    /// A subquery in `FROM` that needs a query of its own. If it has a name from `WITH`, there's only one for all places where it's
    /// used.
    pub fn table_of(&self, query: &ast::Query, clauses: &Clauses, is_named: bool, outer: Option<&dyn Outer>) -> Result<(Origin, Schema)> {
        let id = id(query);
        if let Some(schema) = self.known.results.get(&id) {
            return Ok((Origin::Known(id), schema.clone()));
        }
        let before = self.state.borrow().named.get(&id).copied();
        let number = match before {
            Some(number) => {
                self.state.borrow_mut().queries[number].shared = Some(id);
                number
            }
            None => {
                let number = self.add(clauses.resolve(self, outer)?);
                if is_named {
                    self.state.borrow_mut().named.insert(id, number);
                }
                number
            }
        };
        Ok((Origin::Query(number), self.state.borrow().queries[number].schema()))
    }

    /// Finds out what a subquery is like, without keeping anything else of it.
    fn look(&self, query: &ast::Query, scope: &mut dyn Scope) -> Result<Rc<Look>> {
        if let Some(look) = self.state.borrow().looks.get(&id(query)) {
            return Ok(look.clone());
        }
        let around = scope.around();
        let (was_looking, queries, first) = {
            let state = &mut *self.state.borrow_mut();
            (std::mem::replace(&mut state.is_looking, true), state.queries.len(), state.first.len())
        };
        let recorder = Recorder { scope: RefCell::new(scope), used: RefCell::default() };
        let resolved = Clauses::new(query, around.named).and_then(|clauses| clauses.resolve(self, Some(&recorder)));
        let state = &mut *self.state.borrow_mut();
        state.is_looking = was_looking;
        state.queries.truncate(queries);
        state.first.truncate(first);
        state.named.retain(|_, number| *number < queries);
        let look = Rc::new(Look { outer: recorder.used.into_inner(), types: resolved?.types() });
        state.looks.insert(id(query), look.clone());
        Ok(look)
    }

    /// The value of a subquery that doesn't depend on the query around it.
    fn constant(&self, query: &ast::Query, wanted: Wanted, scope: &mut dyn Scope) -> Result<Expr> {
        let id = id(query);
        if let Some(value) = self.known.values.get(&id) {
            return Ok(value.clone());
        }
        let look = self.look(query, scope)?;
        if let Some(name) = look.outer.first() {
            return unsupported(format!("a subquery that uses `{name}` of the query around it"));
        }
        let ty = match (wanted, &look.types[..]) {
            (Wanted::Exists, _) => Type::Boolean,
            (Wanted::Value, [ty]) => *ty,
            (Wanted::Value, types) => return unsupported(format!("a subquery with {} columns as a value", types.len())),
        };
        let is_new = !self.state.borrow().is_looking && self.state.borrow().first.iter().all(|first| first.subquery != id);
        if is_new {
            let Query { plan, names, .. } = Clauses::new(query, scope.around().named)?.resolve(self, None)?;
            let query = match wanted {
                Wanted::Value => Query::new(plan.with_at_most(2), names),
                // Its columns don't matter.
                Wanted::Exists => {
                    let Plan::Project { input, .. } = plan.with_at_most(1) else { unreachable!("the front end picks columns at the end") };
                    Query::new(Plan::Project { input, columns: vec![Expr::constant(1, Type::Int32)] }, vec!["1".into()])
                }
            };
            let query = self.add(query);
            self.state.borrow_mut().first.push(First { query, subquery: id, wanted, is_ready: false });
        }
        Ok(Expr::unknown(ty))
    }
}

/// The value of an expression that is a subquery.
pub fn value(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let context = scope.around().context;
    match expr {
        ast::Expr::Subquery(query) => context.constant(query, Wanted::Value, scope),
        ast::Expr::Exists { subquery, negated } => {
            let exists = context.constant(subquery, Wanted::Exists, scope)?;
            Ok(if *negated { super::expression::not(exists) } else { exists })
        }
        _ => unsupported(expr),
    }
}

impl Query {
    /// What's known about its result before it runs.
    pub fn schema(&self) -> Schema {
        let columns = self.names.iter().zip(self.types()).map(|(name, ty)| Column::new(name, ty, true)).collect();
        Schema { most_rows: usize::MAX, estimated_rows: usize::MAX, columns, unsupported: vec![] }
    }
}

impl Plan {
    /// The same with a limit, if all that matters is how many rows there are, up to this many.
    fn with_at_most(self, most: usize) -> Plan {
        let Plan::Project { input, columns } = self else { unreachable!("the front end picks columns at the end") };
        let input = match *input {
            Plan::Limit { input, offset, rows } => Plan::Limit { input, offset, rows: Some(rows.map_or(most, |rows| rows.min(most))) },
            // The order makes no difference.
            Plan::Sort { input, .. } => Plan::Limit { input, offset: 0, rows: Some(most) },
            input => Plan::Limit { input: Box::new(input), offset: 0, rows: Some(most) },
        };
        Plan::Project { input: Box::new(input), columns }
    }
}

/// Whether a value is known without running anything.
pub fn is_constant(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Constant(_) | ExprKind::Text(_) | ExprKind::Null | ExprKind::Unknown)
}
