//! Statements can have very long and very deep expressions, mostly if another program has written them. Nearly everything here goes through them with functions
//! that call themselves, so this makes sure that there's enough of the stack for that:
//!
//! - **The parser** makes a level for each operator, so 10,000 conditions with `OR` in between are 10,000 levels. [`Balance`] turns them into 14 right after that,
//!   and an [`Expr`](crate::Expr) even has all of them on a single one.
//! - **Everything else** can only be so deep, or [`depth`] returns an error.
//! - **A larger stack** is there for the rest, see [`with_levels`]. Usually, the one that's there is large enough.

use super::walk::walk;
use crate::{Error, Result};
use sqlparser::{
    ast::{self, BinaryOperator, Visitor, VisitorMut},
    tokenizer::{Token, TokenWithSpan},
};
use std::{collections::HashSet, ops::ControlFlow};

/// How deep expressions can be. Brackets alone don't count.
pub const DEEPEST: usize = 1000;
/// Each subquery takes as many of these as three expressions.
const LEVELS_OF_QUERY: usize = 3;
/// The parser also counts brackets, and other steps in between.
pub const DEEPEST_FOR_PARSER: usize = 3 * DEEPEST;

/// About how much of the stack a level can take while a statement is planned.
const PER_LEVEL: usize = 16 << 10;
/// The same for a level that only becomes a part of the syntax tree, or goes away with it.
const PER_NODE: usize = 512;
/// What's left for everything that has nothing to do with the statement.
const SPARE: usize = 512 << 10;

/// Runs something that plans a statement with this many [levels](depth), on a larger stack if that's needed.
pub fn with_levels<T>(levels: usize, run: impl FnOnce() -> T) -> T {
    with_stack(levels * PER_LEVEL, run)
}

/// The same for something that parses a statement with at most [this many](most_nodes) nodes within each other.
pub fn while_parsing<T>(nodes: usize, parse: impl FnOnce() -> T) -> T {
    with_stack(nodes * PER_NODE + nodes.min(DEEPEST_FOR_PARSER) * PER_LEVEL, parse)
}

fn with_stack<T>(size: usize, run: impl FnOnce() -> T) -> T {
    // It only takes memory once something uses it.
    stacker::maybe_grow(SPARE + size, SPARE + size, run)
}

/// The syntax tree of these tokens isn't deeper than this, because each level needs one of them, and what comes after a comma is next to what's before it.
pub fn most_nodes(tokens: &[TokenWithSpan]) -> usize {
    let (mut around, mut here, mut most) = (vec![], 0, 0);
    for TokenWithSpan { token, .. } in tokens {
        match token {
            Token::Whitespace(_) => continue,
            Token::LParen | Token::LBracket | Token::LBrace => around.push(here),
            Token::RParen | Token::RBracket | Token::RBrace => here = around.pop().unwrap_or(0),
            Token::Comma => here = around.last().copied().unwrap_or(0),
            _ => {}
        }
        here += 1;
        most = most.max(here);
    }
    most
}

/// How many brackets there are within each other at most.
pub fn most_brackets(tokens: &[TokenWithSpan]) -> usize {
    let (mut here, mut most) = (0_usize, 0);
    for TokenWithSpan { token, .. } in tokens {
        match token {
            Token::LParen => here += 1,
            Token::RParen => here = here.saturating_sub(1),
            _ => {}
        }
        most = most.max(here);
    }
    most
}

/// Makes long chains of `AND` and `OR` as flat as possible. They still mean the same, and are written in the same way.
pub struct Balance;

impl VisitorMut for Balance {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
        let ast::Expr::BinaryOp { left, op: op @ (BinaryOperator::And | BinaryOperator::Or), right } = expr else { return ControlFlow::Continue(()) };
        let is_same = |side: &ast::Expr| matches!(side, ast::Expr::BinaryOp { op: other, .. } if other == op);
        // That's how the parser puts them together. After this, the right side has half of them.
        if is_same(left) && !is_same(right) {
            let op = op.clone();
            let mut parts = vec![];
            let mut rest = std::mem::replace(expr, nothing());
            loop {
                match rest {
                    ast::Expr::BinaryOp { left, op: other, right } if other == op => {
                        parts.push(*right);
                        rest = *left;
                    }
                    first => {
                        parts.push(first);
                        break;
                    }
                }
            }
            *expr = in_halves(parts.len(), &mut parts.into_iter().rev(), &op);
        }
        ControlFlow::Continue(())
    }
}

/// Something that takes no memory.
fn nothing() -> ast::Expr {
    ast::Expr::value(ast::Value::Null)
}

/// The next ones of these conditions, as a single one.
pub fn in_halves(count: usize, parts: &mut impl Iterator<Item = ast::Expr>, op: &BinaryOperator) -> ast::Expr {
    if count == 1 {
        return parts.next().expect("there are as many as that");
    }
    let left = Box::new(in_halves(count.div_ceil(2), parts, op));
    ast::Expr::BinaryOp { left, op: op.clone(), right: Box::new(in_halves(count / 2, parts, op)) }
}

/// How many levels everything in a statement can have together, because some of it becomes a part of something else. That's what [`with_levels`] needs. It's an
/// error if an expression is too deep.
pub fn depth(query: &ast::Query) -> Result<usize> {
    let mut levels = Levels::default();
    match walk(query, &mut levels) {
        ControlFlow::Continue(()) => Ok(levels.of_queries),
        ControlFlow::Break(()) => Err(Error::TooDeep),
    }
}

#[derive(Default)]
struct Levels {
    /// How many expressions there are around the current place.
    here: usize,
    /// How many levels these can become, and the most so far in each of the queries around it.
    weight: usize,
    most: Vec<usize>,
    /// Of all queries that are done.
    of_queries: usize,
}

/// How many levels an expression can become. The alternatives of a `CASE` are one within the other, and so are the arguments of functions such as `coalesce`.
fn weight(expr: &ast::Expr) -> usize {
    match expr {
        ast::Expr::Case { conditions, .. } => 1 + conditions.len(),
        ast::Expr::Function(ast::Function { args: ast::FunctionArguments::List(list), .. }) => 1 + list.args.len(),
        _ => 1,
    }
}

/// How many levels the items of a `SELECT` add to each other, because those with a name can become a part of the others that use it.
fn levels_of_names(select: &ast::Select) -> usize {
    #[derive(Default)]
    struct Names(HashSet<String>);
    impl Visitor for Names {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if let ast::Expr::Identifier(name) = expr {
                self.0.insert(name.value.to_lowercase());
            }
            ControlFlow::Continue(())
        }
    }
    #[derive(Default)]
    struct Weight {
        here: usize,
        most: usize,
    }
    impl Visitor for Weight {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            self.here += weight(expr);
            self.most = self.most.max(self.here);
            ControlFlow::Continue(())
        }

        fn post_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            self.here -= weight(expr);
            ControlFlow::Continue(())
        }
    }
    let named = select.projection.iter().filter_map(|item| if let ast::SelectItem::ExprWithAlias { expr, alias } = item { Some((expr, alias.value.to_lowercase())) } else { None });
    let named: Vec<(&ast::Expr, String)> = named.collect();
    if named.is_empty() {
        return 0;
    }
    let mut names = Names::default();
    _ = walk(select, &mut names);
    named.into_iter().filter(|(_, name)| names.0.contains(name)).map(|(expr, _)| {
        let mut weight = Weight::default();
        _ = walk(expr, &mut weight);
        weight.most
    }).sum()
}

fn own_level(expr: &ast::Expr) -> usize {
    !matches!(expr, ast::Expr::Nested(_)) as usize
}

impl Levels {
    fn enter(&mut self, levels: usize, weight: usize) -> ControlFlow<()> {
        self.here += levels;
        self.weight += weight;
        if self.here > DEEPEST { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    }
}

impl Visitor for Levels {
    type Break = ();

    fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
        self.enter(LEVELS_OF_QUERY, LEVELS_OF_QUERY)?;
        self.most.push(self.weight);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
        self.of_queries += self.most.pop().expect("it was visited before");
        self.here -= LEVELS_OF_QUERY;
        self.weight -= LEVELS_OF_QUERY;
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &ast::Select) -> ControlFlow<()> {
        self.of_queries += levels_of_names(select);
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
        self.enter(own_level(expr), weight(expr))?;
        if let Some(most) = self.most.last_mut() {
            *most = self.weight.max(*most);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
        self.here -= own_level(expr);
        self.weight -= weight(expr);
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Statement, Zone};
    use sqlparser::{dialect::DuckDbDialect, parser::Parser};

    /// How many levels of operators there are.
    fn levels(expr: &ast::Expr) -> usize {
        if let ast::Expr::BinaryOp { left, right, .. } = expr { 1 + levels(left).max(levels(right)) } else { 0 }
    }

    #[test]
    fn chains_become_flat() {
        for (count, expected) in [(1, 0), (2, 1), (3, 2), (4, 2), (5, 3), (64, 6), (1000, 10)] {
            for op in [" AND ", " OR "] {
                let text = (0..count).map(|i| format!("c{i}")).collect::<Vec<_>>().join(op);
                let mut expr = Parser::new(&DuckDbDialect).try_with_sql(&text).unwrap().parse_expr().unwrap();
                assert_eq!(levels(&expr), count - 1);
                _ = super::super::walk::walk_mut(&mut expr, &mut Balance);
                assert_eq!((levels(&expr), expr.to_string()), (expected, text));
            }
        }
    }

    #[test]
    fn chains_within_each_other() {
        let text = "a AND b AND c AND d OR e AND f OR (g OR h OR i OR j OR k) AND l OR NOT (m AND n AND o AND p AND q) OR r";
        let mut expr = Parser::new(&DuckDbDialect).try_with_sql(text).unwrap().parse_expr().unwrap();
        _ = super::super::walk::walk_mut(&mut expr, &mut Balance);
        assert_eq!(expr.to_string(), text);
    }

    #[test]
    fn levels_of_statements() {
        let levels = |sql: &str| Statement::new(sql, Zone::utc(), &[]).map(|statement| statement.levels());
        let of_query = |own: usize| LEVELS_OF_QUERY + own;
        assert_eq!(levels("SELECT 1").unwrap(), of_query(1));
        assert_eq!(levels("SELECT a + b * c, d FROM t").unwrap(), of_query(3));
        // All of these can end up within each other.
        assert_eq!(levels("SELECT coalesce(a, b, c) FROM t").unwrap(), of_query(5));
        assert_eq!(levels("WITH q AS (SELECT a + 1 AS b FROM t) SELECT b + 1 FROM q").unwrap(), of_query(2) + 2 * LEVELS_OF_QUERY + 2);
        // An item can become a part of others that use its name.
        assert_eq!(levels("SELECT a + 1 AS b, b + 1 AS c, 7 AS d FROM t WHERE c > 5").unwrap(), of_query(2) + 2 * 2);
        // Conditions with `OR` in between are next to each other.
        let long = |count: usize| format!("SELECT a FROM t WHERE {}", vec!["a = 1"; count].join(" OR "));
        assert_eq!(levels(&long(1024)).unwrap(), of_query(12));
        assert!(matches!(levels(&format!("SELECT {}", vec!["a"; DEEPEST + 2].join(" + "))), Err(Error::TooDeep)));
        assert!(levels(&format!("SELECT {}", vec!["a"; DEEPEST - 10].join(" + "))).is_ok());
    }
}
