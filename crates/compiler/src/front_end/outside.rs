//! Aggregates in a subquery that are only about the query around it. As in standard SQL, they belong to that query:
//!
//! ```text
//! SELECT k, (SELECT count(*) FROM b WHERE b.x < sum(a.x)) FROM a GROUP BY k
//! ```
//!
//! Which names are from outside is only known while the subquery is resolved. So once such an aggregate is found, it gets a mark, and
//! the whole statement is resolved again. There's one mark for each query that it's further out. For the subquery, it's then a name like
//! the one of a column.

use super::{as_of, expression::{is_aggregate, is_grouping}, random, subqueries::Context, unsupported, walk::{walk, walk_mut}};
use crate::{Error, Result};
use sqlparser::{
    ast::{self, Ident, ObjectNamePart, SetExpr, Visitor, VisitorMut},
    tokenizer::Location,
};
use std::{collections::HashSet, ops::ControlFlow};

/// Comes before the name of the function. A name in SQL can only have a space within quotes.
const MARK: &str = "outer query";

/// How many queries further out something belongs.
fn marks(function: &ast::Function) -> usize {
    function.name.0.iter().take_while(|part| matches!(part, ObjectNamePart::Identifier(name) if name.value == MARK)).count()
}

/// Whether this is something that a table or a query further out has a value for.
pub fn is_name(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Identifier(_) | ast::Expr::CompoundIdentifier(_) => true,
        ast::Expr::Function(function) => marks(function) > 0,
        _ => false,
    }
}

fn place(function: &ast::Function) -> Location {
    let Some(ObjectNamePart::Identifier(name)) = function.name.0.last() else { unreachable!("aggregates have simple names") };
    name.span.start
}

/// An aggregate that has to be marked once more. The error isn't shown to anybody.
pub fn found(function: &ast::Function, context: &Context) -> Error {
    context.is_outside(place(function));
    Error::Unsupported(format!("`{function}` in a subquery"))
}

/// Something in a subquery that isn't about its own tables, as it's called in the query around it.
pub fn seen_from_outside(expr: &ast::Expr) -> ast::Expr {
    with_other_marks(expr, |name| _ = name.remove(0))
}

/// The same the other way around: how it's called so many queries further in.
pub fn seen_from_inside(expr: &ast::Expr, queries: usize) -> ast::Expr {
    with_other_marks(expr, |name| _ = name.splice(..0, vec![mark_of_one(); queries]))
}

fn mark_of_one() -> ObjectNamePart {
    ObjectNamePart::Identifier(Ident::new(MARK))
}

/// Changes the names of all aggregates in there that belong further out.
fn with_other_marks(expr: &ast::Expr, change: impl Fn(&mut Vec<ObjectNamePart>)) -> ast::Expr {
    struct Changer<F>(F);
    impl<F: Fn(&mut Vec<ObjectNamePart>)> VisitorMut for Changer<F> {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
            if let ast::Expr::Function(function) = expr
                && marks(function) > 0
            {
                (self.0)(&mut function.name.0);
            }
            ControlFlow::Continue(())
        }
    }
    let mut expr = expr.clone();
    _ = walk_mut(&mut expr, &mut Changer(change));
    expr
}

/// A name for the query around, which may be an aggregate that belongs even further out.
pub fn name_outside(name: &ast::Expr, context: &Context) -> Result<ast::Expr> {
    match name {
        ast::Expr::Function(function) if marks(function) == 0 => Err(found(function, context)),
        name => Ok(seen_from_outside(name)),
    }
}

/// Adds a mark to the aggregate at a place.
pub fn mark(query: &mut ast::Query, at: Location) {
    struct Marker(Location);
    impl VisitorMut for Marker {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
            if let ast::Expr::Function(function) = expr
                && (marks(function) > 0 || is_aggregate(function) || is_grouping(function))
                && place(function) == self.0
            {
                function.name.0.insert(0, mark_of_one());
            }
            ControlFlow::Continue(())
        }
    }
    _ = walk_mut(query, &mut Marker(at));
}

/// For texts that people see.
pub fn without_marks(text: String) -> String {
    random::without_numbers(as_of::without_marks(text.replace(&format!("{MARK}."), "")))
}

/// The queries on both sides of a `UNION` are as far in as all of it.
fn is_level(query: &ast::Query) -> bool {
    !matches!(*query.body, SetExpr::SetOperation { .. })
}

/// Finds the aggregates that belong to a query, each of them once. They can also be in a subquery of it.
#[derive(Default)]
pub struct FindAggregates {
    /// How many subqueries it's in.
    subqueries: usize,
    pub found: Vec<ast::Expr>,
    /// The same ones. Some statements have hundreds of them.
    known: HashSet<ast::Expr>,
}

impl Visitor for FindAggregates {
    type Break = ();

    fn pre_visit_query(&mut self, query: &ast::Query) -> ControlFlow<()> {
        self.subqueries += is_level(query) as usize;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &ast::Query) -> ControlFlow<()> {
        self.subqueries -= is_level(query) as usize;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
        if let ast::Expr::Function(function) = expr
            && marks(function) == self.subqueries
        {
            let own = (0..self.subqueries).fold(expr.clone(), |expr, _| seen_from_outside(&expr));
            if matches!(&own, ast::Expr::Function(function) if is_aggregate(function)) && self.known.insert(own.clone()) {
                self.found.push(own);
            }
        }
        ControlFlow::Continue(())
    }
}

/// The names of columns in an expression, but not those in its subqueries. An aggregate that belongs further out is a name as well.
pub fn names(expr: &ast::Expr) -> Vec<ast::Expr> {
    #[derive(Default)]
    struct Names {
        /// How many subqueries and such aggregates it's in.
        within: usize,
        found: Vec<ast::Expr>,
    }
    impl Visitor for Names {
        type Break = ();

        fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
            self.within += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
            self.within -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if self.within == 0 {
                // Without that, a random number would look like something that only depends on the columns in it.
                self.found.extend(if random::is_numbered(expr) { Some(random::name_of_row()) } else { is_name(expr).then(|| expr.clone()) });
            }
            self.within += matches!(expr, ast::Expr::Function(_) if is_name(expr)) as usize;
            ControlFlow::Continue(())
        }

        fn post_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            self.within -= matches!(expr, ast::Expr::Function(_) if is_name(expr)) as usize;
            ControlFlow::Continue(())
        }
    }
    let mut names = Names::default();
    _ = walk(expr, &mut names);
    names.found
}

/// The value of a name in the query around, which has to know it.
pub fn known<T>(name: &ast::Expr, value: Option<T>) -> Result<T> {
    // The rows that this is about aren't grouped, such as in `WHERE`.
    value.map_or_else(|| unsupported(format!("`{name}` here")), Ok)
}
