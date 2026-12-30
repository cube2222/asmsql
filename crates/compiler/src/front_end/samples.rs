//! Samples of a table, or of everything in `FROM`:
//!
//! ```text
//! FROM t TABLESAMPLE 10%             (SELECT * FROM t WHERE random() < 0.1) AS t
//! FROM t USING SAMPLE 5 ROWS         (SELECT * FROM t ORDER BY random() LIMIT 5) AS t
//! FROM t JOIN u ... USING SAMPLE 10%     another condition in WHERE
//! ```
//!
//! As in DuckDB, `USING SAMPLE` comes at the end of a query, but takes its rows before `WHERE`.

use super::{random::{NUMBERED, call, constant, number}, statement::parsed, unsupported, walk::walk_mut};
use crate::Result;
use sqlparser::{
    ast::{self, Ident, SetExpr, TableAlias, TableFactor, VisitorMut},
    keywords::Keyword,
    tokenizer::{Location, Token, TokenWithSpan},
};
use std::ops::ControlFlow;

/// Writes `TABLESAMPLE 10%` as `TABLESAMPLE 10 PERCENT`, and `RESERVOIR (10 ROWS)` as `(10 ROWS)`, which is all that the parser knows.
pub fn with_simple_samples(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let is_word = |token: &Token, keyword: &str| matches!(token, Token::Word(word) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(keyword));
    let mut result: Vec<TokenWithSpan> = Vec::with_capacity(tokens.len());
    let mut in_sample = false;
    for token in tokens {
        match &token.token {
            Token::Word(word) if word.keyword == Keyword::TABLESAMPLE => in_sample = true,
            word if in_sample && is_word(word, "reservoir") => continue,
            Token::Mod if in_sample => {
                result.push(TokenWithSpan::new(Token::make_keyword("PERCENT"), token.span));
                in_sample = false;
                continue;
            }
            Token::Whitespace(_) | Token::LParen | Token::Number(..) => {}
            Token::Word(word) if matches!(word.keyword, Keyword::BERNOULLI | Keyword::SYSTEM) => {}
            _ => in_sample = false,
        }
        result.push(token);
    }
    result
}

/// Where the next token is that isn't a space.
fn next(tokens: &[TokenWithSpan], from: usize) -> Option<usize> {
    (from..tokens.len()).find(|at| !matches!(tokens[*at].token, Token::Whitespace(_)))
}

fn keyword(token: &TokenWithSpan) -> Option<Keyword> {
    if let Token::Word(word) = &token.token && word.quote_style.is_none() { Some(word.keyword) } else { None }
}

/// What comes after `USING SAMPLE`.
struct Clause {
    number: Token,
    is_percentage: bool,
    seed: Option<Token>,
    /// Where it ends.
    end: usize,
}

impl Clause {
    /// `10`, `10%`, `(10 ROWS)`, `BERNOULLI (10 PERCENT) REPEATABLE (5)`, or `10 PERCENT (bernoulli, 5)`.
    fn at(tokens: &[TokenWithSpan], start: usize) -> Option<Clause> {
        let mut at = next(tokens, start)?;
        let is = |at: Option<usize>, token: Token| at.is_some_and(|at| tokens[at].token == token);
        // All of them take each row on its own.
        let is_method = |at: usize| matches!(&tokens[at].token, Token::Word(word) if ["bernoulli", "system", "reservoir"].iter().any(|name| word.value.eq_ignore_ascii_case(name)));
        let is_number = |at: usize| matches!(tokens[at].token, Token::Number(..));
        let has_method = is_method(at);
        // As in PostgreSQL, a number after one of these is a percentage.
        let is_about_each = has_method && !matches!(&tokens[at].token, Token::Word(word) if word.value.eq_ignore_ascii_case("reservoir"));
        if has_method {
            at = next(tokens, at + 1)?;
        }
        let in_brackets = tokens[at].token == Token::LParen;
        if in_brackets {
            at = next(tokens, at + 1)?;
        }
        let number = tokens[at].token.clone();
        if !is_number(at) || has_method && !in_brackets {
            return None;
        }
        let mut clause = Clause { number, is_percentage: false, seed: None, end: at + 1 };
        // What comes next, unless it's something else.
        let take = |clause: &mut Clause, is_it: &dyn Fn(usize) -> bool| {
            let next = next(tokens, clause.end).filter(|at| is_it(*at));
            clause.end = next.map_or(clause.end, |at| at + 1);
            next
        };
        clause.is_percentage = take(&mut clause, &|at| tokens[at].token == Token::Mod || keyword(&tokens[at]) == Some(Keyword::PERCENT)).is_some();
        if !clause.is_percentage {
            let has_unit = take(&mut clause, &|at| keyword(&tokens[at]) == Some(Keyword::ROWS)).is_some();
            clause.is_percentage = is_about_each && !has_unit;
        }
        if in_brackets {
            take(&mut clause, &|at| tokens[at].token == Token::RParen)?;
        }
        let has_seed = if has_method {
            take(&mut clause, &|at| keyword(&tokens[at]) == Some(Keyword::REPEATABLE)).is_some() && take(&mut clause, &|at| tokens[at].token == Token::LParen).is_some()
        } else if !in_brackets && is(next(tokens, clause.end), Token::LParen) {
            take(&mut clause, &|_| true);
            take(&mut clause, &is_method)?;
            take(&mut clause, &|at| tokens[at].token == Token::Comma).is_some()
        } else {
            return Some(clause);
        };
        if has_seed {
            clause.seed = Some(tokens[take(&mut clause, &is_number)?].token.clone());
        }
        if has_seed || !has_method {
            take(&mut clause, &|at| tokens[at].token == Token::RParen)?;
        }
        Some(clause)
    }
}

/// Moves `USING SAMPLE` to where the tables are. If there are several, a percentage of their pairs is a condition.
pub fn with_samples_of_tables(mut tokens: Vec<TokenWithSpan>) -> Result<Vec<TokenWithSpan>> {
    // The first tokens stay where they are for the others.
    for using in (0..tokens.len()).rev() {
        if keyword(&tokens[using]) != Some(Keyword::USING) {
            continue;
        }
        let Some(sample) = next(&tokens, using + 1).filter(|at| keyword(&tokens[*at]) == Some(Keyword::SAMPLE)) else { continue };
        let Some(Clause { number: amount, is_percentage, seed, end }) = Clause::at(&tokens, sample + 1) else { continue };
        let written: String = tokens[using..end].iter().map(|token| token.token.to_string()).collect();
        // Everything between the start of the query and this that isn't in brackets.
        let (mut depth, mut own) = (0, vec![]);
        for at in (0..using).rev() {
            match &tokens[at].token {
                Token::RParen => depth += 1,
                Token::LParen if depth == 0 => break,
                Token::LParen => depth -= 1,
                Token::SemiColon => break,
                Token::Whitespace(_) => {}
                _ if depth > 0 => {}
                _ if matches!(keyword(&tokens[at]), Some(Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT)) => break,
                _ => own.push(at),
            }
        }
        own.reverse();
        let is_from = |position: usize| keyword(&tokens[own[position]]) == Some(Keyword::FROM) && (position == 0 || keyword(&tokens[own[position - 1]]) != Some(Keyword::DISTINCT));
        let Some(from) = (0..own.len()).find(|position| is_from(*position)) else { return unsupported(format!("`{written}` without `FROM`")) };
        let ends = |at: &&usize| matches!(keyword(&tokens[**at]), Some(Keyword::SELECT | Keyword::WHERE | Keyword::GROUP | Keyword::HAVING | Keyword::QUALIFY | Keyword::WINDOW));
        let after = own[from + 1..].iter().find(ends).copied();
        let has_several = own[from + 1..].iter().take_while(|at| Some(**at) != after).any(|at| tokens[*at].token == Token::Comma || keyword(&tokens[*at]) == Some(Keyword::JOIN));
        let span = tokens[using].span;
        let new = |all: Vec<Token>| all.into_iter().map(move |token| TokenWithSpan::new(token, span));
        let word = |word: &str| Token::make_keyword(word);
        tokens.drain(using..end);
        let after = after.unwrap_or(using);
        if !has_several {
            let unit = word(if is_percentage { "PERCENT" } else { "ROWS" });
            let seed = seed.map(|seed| [word("REPEATABLE"), Token::LParen, seed, Token::RParen]).into_iter().flatten();
            let sample = [word("TABLESAMPLE"), Token::LParen, amount, unit, Token::RParen].into_iter().chain(seed).collect();
            tokens.splice(after..after, new(sample));
            continue;
        }
        if !is_percentage || seed.is_some() {
            return unsupported(format!("`{written}` over several tables, unless it's a percentage. A subquery with all columns can have it, as in `FROM (SELECT * FROM a JOIN b USING (x)) USING SAMPLE 10`"));
        }
        let condition = |rest: Option<Token>| [word("random"), Token::LParen, Token::RParen, Token::Mul, Token::Number("100".into(), false), Token::Lt, amount.clone()].into_iter().chain(rest);
        if keyword(&tokens[after.min(tokens.len() - 1)]) == Some(Keyword::WHERE) && after < using {
            let last = own.iter().skip_while(|at| **at <= after).find(|at| matches!(keyword(&tokens[**at]), Some(Keyword::SELECT | Keyword::GROUP | Keyword::HAVING | Keyword::QUALIFY | Keyword::WINDOW)));
            let last = last.copied().unwrap_or(using);
            tokens.splice(last..last, new(vec![Token::RParen]));
            tokens.splice(after + 1..after + 1, new(condition(Some(word("AND"))).chain([Token::LParen]).collect()));
        } else {
            tokens.splice(after..after, new([word("WHERE")].into_iter().chain(condition(None)).collect()));
        }
    }
    Ok(tokens)
}

/// Turns samples of tables into subqueries.
pub fn samples_as_subqueries(query: &mut ast::Query, new_place: &mut dyn FnMut() -> Location) -> Result<()> {
    struct Samples<'a> {
        new_place: &'a mut dyn FnMut() -> Location,
        result: Result<()>,
    }
    impl VisitorMut for Samples<'_> {
        type Break = ();

        fn post_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
            let (TableFactor::Table { sample, .. } | TableFactor::Derived { sample, .. }) = table else { return ControlFlow::Continue(()) };
            let Some(ast::TableSampleKind::AfterTableAlias(sample) | ast::TableSampleKind::BeforeTableAlias(sample)) = sample.take() else { return ControlFlow::Continue(()) };
            self.result = as_subquery(table, &sample, (self.new_place)());
            if self.result.is_err() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    let mut samples = Samples { new_place, result: Ok(()) };
    _ = walk_mut(query, &mut samples);
    samples.result
}

/// How a table is called, for a subquery that takes its place. If it has an alias with names for its columns, that stays as well.
pub fn own_name(table: &TableFactor) -> Option<TableAlias> {
    let alias = match table {
        TableFactor::Table { name, alias, .. } => alias.clone().or_else(|| {
            let name = name.0.last().and_then(|part| part.as_ident()).map(|name| &name.value[..]).unwrap_or_default();
            // The same as for the table itself.
            let file = name.rsplit('/').next().and_then(|file| file.split('.').next()).unwrap_or(name);
            Some(TableAlias { explicit: true, name: Ident::with_quote('"', file), columns: vec![], at: None })
        }),
        TableFactor::Derived { alias, .. } | TableFactor::TableFunction { alias, .. } | TableFactor::Function { alias, .. } | TableFactor::UNNEST { alias, .. } | TableFactor::NestedJoin { alias, .. } => alias.clone(),
        _ => None,
    };
    alias.map(|alias| TableAlias { columns: vec![], ..alias })
}

/// As in PostgreSQL, a number after `BERNOULLI` or `SYSTEM` is a percentage. Without one of them, it's a number of rows, as in DuckDB. Both of them look at each row on its own.
fn as_subquery(table: &mut TableFactor, sample: &ast::TableSample, place: Location) -> Result<()> {
    let ast::TableSample { modifier: ast::TableSampleModifier::TableSample, name, quantity: Some(ast::TableSampleQuantity { value, unit, .. }), seed, bucket: None, offset: None } = sample else {
        return unsupported(sample);
    };
    let has_method = match name {
        None => false,
        Some(ast::TableSampleMethod::Bernoulli | ast::TableSampleMethod::System) => true,
        Some(_) => return unsupported(sample),
    };
    // All calls with the same seed return the same.
    let random = match seed {
        Some(ast::TableSampleSeed { value, .. }) => match constant(&ast::Expr::Value(value.clone())) {
            Some(seed) => call(&format!("{NUMBERED}random"), [number(0), number(seed.to_bits() as i64)]),
            None => return unsupported(sample),
        },
        None => call("random", []),
    };
    let is_percentage = unit.as_ref().map_or(has_method, |unit| *unit == ast::TableSampleUnit::Percent);
    let mut subquery = if is_percentage {
        let Some(percentage @ 0.0..=100.0) = constant(value) else { return unsupported(format!("`{sample}`, because a percentage is a number from 0 to 100")) };
        let mut subquery = parsed("SELECT * FROM t WHERE true");
        let SetExpr::Select(select) = &mut *subquery.body else { unreachable!("it's a `SELECT`") };
        select.selection = Some(ast::Expr::BinaryOp { left: Box::new(random), op: ast::BinaryOperator::Lt, right: Box::new(number(percentage / 100.0)) });
        subquery
    } else {
        let mut subquery = parsed("SELECT * FROM t ORDER BY true LIMIT 1");
        let Some(ast::OrderBy { kind: ast::OrderByKind::Expressions(keys), .. }) = &mut subquery.order_by else { unreachable!("it's sorted") };
        keys[0].expr = random;
        subquery.limit_clause = Some(ast::LimitClause::LimitOffset { limit: Some(value.clone()), offset: None, limit_by: vec![] });
        subquery
    };
    let SetExpr::Select(select) = &mut *subquery.body else { unreachable!("it's a `SELECT`") };
    select.select_token.0.span.start = place;
    let alias = own_name(table);
    std::mem::swap(&mut select.from[0].relation, table);
    *table = TableFactor::Derived { lateral: false, subquery, alias, sample: None };
    Ok(())
}
