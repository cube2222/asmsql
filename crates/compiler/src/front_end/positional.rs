//! `a POSITIONAL JOIN b` puts the first row of one table next to the first one of the other, and so on, as in DuckDB. If one of them has fewer rows, its columns are null in the rest.
//!
//! ```text
//! (SELECT *, row_number() OVER () AS "position in the join" FROM a) AS a FULL JOIN (SELECT *, row_number() ...  FROM b) AS b USING ("position in the join")
//! ```
//!
//! That column [isn't a part of `*`](POSITION). The rows come in this order, as long as the query around it only filters and calculates.

use super::{samples::own_name, star::has_aggregate, statement::parsed, unsupported};
use crate::Result;
use sqlparser::{
    ast::{self, Ident, JoinConstraint, JoinOperator, SetExpr, TableFactor},
    tokenizer::{Location, Token, TokenWithSpan},
};

/// The name of the column with the position.
pub const POSITION: &str = "position in the join";

/// The parser doesn't know it. But it can read `GLOBAL` before any join, and nothing else uses that before a `CROSS JOIN`.
pub fn with_marks(mut tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let is_word = |token: &TokenWithSpan, name: &str| matches!(&token.token, Token::Word(word) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(name));
    let is_space = |token: &TokenWithSpan| matches!(token.token, Token::Whitespace(_));
    for at in (0..tokens.len()).rev() {
        if is_word(&tokens[at], "positional") && tokens[at + 1..].iter().find(|token| !is_space(token)).is_some_and(|next| is_word(next, "join")) {
            let span = tokens[at].span;
            tokens.splice(at..=at, ["GLOBAL", "CROSS"].map(|word| TokenWithSpan::new(Token::make_keyword(word), span)));
        }
    }
    tokens
}

/// Turns these joins into others. `new_place` returns a place that nothing else has.
pub fn as_full_joins(query: &mut ast::Query, new_place: &mut dyn FnMut() -> Location) -> Result<()> {
    let SetExpr::Select(select) = &mut *query.body else { return Ok(()) };
    let mut has_any = false;
    for table in &mut select.from {
        let is_positional = |join: &ast::Join| join.global && matches!(join.join_operator, JoinOperator::CrossJoin(_));
        if !table.joins.iter().any(is_positional) {
            continue;
        }
        if !table.joins.iter().all(is_positional) {
            return unsupported("a `POSITIONAL JOIN` next to other joins. Put one of them into a subquery");
        }
        has_any = true;
        number_rows(&mut table.relation, new_place());
        for join in &mut table.joins {
            number_rows(&mut join.relation, new_place());
            join.global = false;
            join.join_operator = JoinOperator::FullOuter(JoinConstraint::Using(vec![vec![Ident::with_quote('"', POSITION)].into()]));
        }
    }
    let is_only_about_rows = select.from.len() == 1 && select.distinct.is_none() && select.having.is_none() && matches!(&select.group_by, ast::GroupByExpr::Expressions(keys, _) if keys.is_empty()) && !has_aggregate(&select.projection);
    if has_any && is_only_about_rows && query.order_by.is_none() {
        let mut sorted = parsed("SELECT 1 ORDER BY x");
        let Some(ast::OrderByKind::Expressions(keys)) = sorted.order_by.as_mut().map(|order| &mut order.kind) else { unreachable!("it's sorted") };
        keys[0].expr = ast::Expr::Identifier(Ident::with_quote('"', POSITION));
        query.order_by = sorted.order_by;
    }
    Ok(())
}

/// A subquery with one more column, which is called the same.
fn number_rows(table: &mut TableFactor, place: Location) {
    let mut query = parsed(&format!("SELECT *, row_number() OVER () AS \"{POSITION}\" FROM t"));
    let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
    select.select_token.0.span.start = place;
    let alias = own_name(table);
    std::mem::swap(&mut select.from[0].relation, table);
    *table = TableFactor::Derived { lateral: false, subquery: query, alias, sample: None };
}
