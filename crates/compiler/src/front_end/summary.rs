//! `SUMMARIZE t`, `SUMMARIZE SELECT ...` and `SUMMARIZE 'file.csv'`: a row about each column, with its smallest and largest values, quantiles and so on.
//!
//! It's a query like any other, but it can only be written once the columns are known. So it becomes a subquery with [a function](CALL) in its place at first:
//!
//! ```text
//! SUMMARIZE t    →    SELECT "the summary"() FROM (FROM t)
//!                →    SELECT unnest(['a', 'b']) AS column_name, unnest([min(a)::VARCHAR, min(b)::VARCHAR]) AS min, ... FROM (FROM t)
//! ```
//!
//! So the table is only read once. Counts of different values and quantiles are [rough](Precision::Rough), which only takes a few hundred kilobytes for each column. With few rows, they're
//! exact all the same.
//!
//! Some columns are in queries of their own, which are put together with `UNION ALL`: those for which something needs groups, and every few hundred if there are very many of them.

use super::{
    Clauses,
    expression::exact,
    star::{Expanded, Star},
    statement::{parsed, parsed_expr as expression},
    tables::TableScope,
    types,
};
use crate::{Result, Type};
use sqlparser::{
    ast::{self, Expr, FunctionArg, FunctionArgExpr, Ident, SelectItem, SetExpr, TableFactor},
    tokenizer::{Location, Token, TokenWithSpan},
};

/// Names of functions that nobody writes by accident. The first one takes the place of all columns.
const CALL: &str = "the summary";
/// `approx_count_distinct` and `approx_quantile`, but without groups, whatever the number of rows is. These are how they're written.
pub const ROUGH_COUNT: &str = "\"rough count\"";
pub const ROUGH_QUANTILE: &str = "\"rough quantile\"";

/// For how many columns a single query is enough. All numbers of a row have to be close enough together for generated code.
const COLUMNS: usize = 120;
/// The same if they need groups.
const COLUMNS_IN_GROUPS: usize = 40;

/// The words that a query can start with.
const STARTS: [&str; 9] = ["select", "from", "with", "values", "table", "pivot", "unpivot", "pivot_wider", "pivot_longer"];

fn is_word(token: &Token, words: &[&str]) -> bool {
    matches!(token, Token::Word(word) if word.quote_style.is_none() && words.iter().any(|other| word.value.eq_ignore_ascii_case(other)))
}

/// Writes each `SUMMARIZE` as a query.
pub fn with_calls(mut tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let is_space = |token: &TokenWithSpan| matches!(token.token, Token::Whitespace(_));
    // From the last one on, so that those within another one are done already.
    for at in (0..tokens.len()).rev().filter(|at| is_word(&tokens[*at].token, &["summarize"])).collect::<Vec<_>>() {
        let before = tokens[..at].iter().rfind(|token| !is_space(token));
        let Some(start) = tokens[at + 1..].iter().position(|token| !is_space(token)).map(|next| at + 1 + next) else { continue };
        let is_statement = before.is_none_or(|before| before.token == Token::LParen) && matches!(tokens[start].token, Token::Word(_) | Token::SingleQuotedString(_) | Token::LParen);
        if !is_statement {
            continue;
        }
        let mut depth = 0;
        let end = tokens[start..].iter().position(|token| {
            match token.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            depth < 0
        });
        let end = end.map_or(tokens.len(), |end| start + end);
        let span = tokens[at].span;
        let new = |token: Token| TokenWithSpan::new(token, span);
        let from = || new(Token::make_keyword("FROM"));
        let mut query = [Token::make_keyword("SELECT"), Token::make_word(CALL, Some('"')), Token::LParen, Token::RParen].map(new).to_vec();
        query.extend([from(), new(Token::LParen)]);
        query.extend((!is_word(&tokens[start].token, &STARTS)).then(from));
        query.extend_from_slice(&tokens[start..end]);
        query.extend([Token::RParen, Token::make_keyword("ORDER"), Token::make_keyword("BY"), Token::Number("1".into(), false)].map(new));
        tokens.splice(at..end, query);
    }
    tokens
}

/// Whether it's the function in place of all columns.
pub fn is_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(function) if function.name.to_string().trim_matches('"') == CALL)
}

/// The columns of the result. The first one is only for the order.
const NUMBER: &str = "number of the column";
const NAMES: [&str; 13] = [NUMBER, "column_name", "column_type", "min", "max", "approx_unique", "avg", "std", "q25", "q50", "q75", "count", "null_percentage"];

/// What's in the result about a column, without its number.
fn cells(column: &Expr, name: &str, ty: Type) -> [Expr; 12] {
    let text = |text: String| Expr::value(ast::Value::SingleQuotedString(text));
    let none = || expression("NULL::VARCHAR");
    let is_number = types::is_exact_number(ty.without_small()) || ty.is_float();
    let is_time_of_day = matches!(ty, Type::Time | Type::TimeNs);
    let is_moment = matches!(ty, Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_));
    let of = |sql: &str| {
        let mut expr = expression(sql);
        put(&mut expr, column);
        expr
    };
    let average = match ty {
        _ if is_number || is_time_of_day => of("avg(x)::VARCHAR"),
        Type::TimestampTz(_) | Type::TimestampTzNs(_) => of("(make_timestamp(avg(epoch_us(x))::BIGINT) AT TIME ZONE 'UTC')::VARCHAR"),
        _ if is_moment => of("make_timestamp(avg(epoch_us(x::TIMESTAMP))::BIGINT)::VARCHAR"),
        _ => none(),
    };
    let quantile = |part: &str| match ty {
        // Large ones are stored in another way, and only a few of their digits matter here.
        Type::Decimal { digits: 19.., .. } | Type::LargeDecimal { .. } => of(&format!("{ROUGH_QUANTILE}(x::DOUBLE, {part})::{}::VARCHAR", ty.name())),
        _ if is_number || is_time_of_day || is_moment => of(&format!("{ROUGH_QUANTILE}(x, {part})::VARCHAR")),
        _ => none(),
    };
    [
        text(name.into()),
        text(ty.name()),
        of("min(x)::VARCHAR"),
        of("max(x)::VARCHAR"),
        of(&format!("{ROUGH_COUNT}(x)")),
        average,
        if is_number { of("stddev(x)::VARCHAR") } else { none() },
        quantile("0.25"),
        quantile("0.5"),
        quantile("0.75"),
        expression("count(*)"),
        of("round(100.0 * (count(*) - count(x)) / nullif(count(*), 0), 2)::DECIMAL(9, 2)"),
    ]
}

/// Puts a column in place of `x`.
fn put(expr: &mut Expr, column: &Expr) {
    struct Put<'a>(&'a Expr);
    impl ast::VisitorMut for Put<'_> {
        type Break = ();

        fn post_visit_expr(&mut self, expr: &mut Expr) -> std::ops::ControlFlow<()> {
            if matches!(expr, Expr::Identifier(name) if name.value == "x" && name.quote_style.is_none()) {
                *expr = self.0.clone();
            }
            std::ops::ControlFlow::Continue(())
        }
    }
    _ = super::walk::walk_mut(expr, &mut Put(column));
}

impl Clauses<'_> {
    /// If this has the function in place of all columns, the query that it stands for.
    pub(super) fn summary(&self, tables: &mut TableScope) -> Result<Option<Expanded>> {
        if !matches!(&self.select.projection[..], [SelectItem::UnnamedExpr(expr)] if is_call(expr)) {
            return Ok(None);
        }
        let mut columns = vec![];
        for (number, column) in tables.listed(&Star::default())?.into_iter().enumerate() {
            let ty = exact(&column.expr, tables)?.ty;
            columns.push((ty, [Expr::value(ast::Value::Number(number.to_string(), false))].into_iter().chain(cells(&column.expr, &column.name, ty)).collect::<Vec<Expr>>()));
        }
        // The smallest struct is a part of the best row, and that needs a group.
        let (in_groups, others): (Vec<_>, Vec<_>) = columns.into_iter().partition(|(ty, _)| matches!(ty, Type::Struct(_) | Type::Map(_)));
        let parts = others.chunks(COLUMNS).chain(in_groups.chunks(COLUMNS_IN_GROUPS));
        let query = |(part, columns): (usize, &[(Type, Vec<Expr>)])| {
            let mut select = self.select.clone();
            // No other query is there.
            let Location { line, column } = select.select_token.0.span.start;
            select.select_token.0.span.start = Location { line, column: column + ((part as u64 + 1) << 40) };
            select.projection = NAMES.iter().enumerate().map(|(at, name)| {
                let mut call = expression("unnest(1)");
                let Expr::Function(ast::Function { args: ast::FunctionArguments::List(list), .. }) = &mut call else { unreachable!("it's a function") };
                let values = Expr::Array(ast::Array { elem: columns.iter().map(|(_, cells)| cells[at].clone()).collect(), named: true });
                list.args = vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(values))];
                SelectItem::ExprWithAlias { expr: call, alias: Ident::with_quote('"', *name) }
            }).collect();
            let mut query = parsed("SELECT 1");
            query.body = Box::new(SetExpr::Select(Box::new(select)));
            query
        };
        let both = |left: Box<ast::Query>, right: Box<ast::Query>| {
            let mut both = parsed("SELECT 1");
            let [left, right] = [left, right].map(|side| Box::new(SetExpr::Query(side)));
            both.body = Box::new(SetExpr::SetOperation { op: ast::SetOperator::Union, set_quantifier: ast::SetQuantifier::All, left, right });
            both
        };
        let all = parts.enumerate().map(query).reduce(both).expect("a table has columns");
        let mut result = parsed("SELECT 1 FROM (SELECT 1)");
        let SetExpr::Select(select) = &mut *result.body else { unreachable!("it's a `SELECT`") };
        let TableFactor::Derived { subquery, .. } = &mut select.from[0].relation else { unreachable!("it's a subquery") };
        *subquery = all;
        select.select_token = self.select.select_token.clone();
        select.projection = NAMES[1..].iter().map(|name| SelectItem::UnnamedExpr(Expr::Identifier(Ident::with_quote('"', *name)))).collect();
        let order = ast::OrderByExpr { expr: Expr::Identifier(Ident::with_quote('"', NUMBER)), options: Default::default(), with_fill: None };
        Ok(Some(Expanded::new(self.select, select.clone()).ordered_by(vec![order])))
    }
}
