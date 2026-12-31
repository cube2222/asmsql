//! Names of files without quotes: `SELECT orders.price FROM orders.parquet`.
//!
//! Some still need them, such as `my-file.csv`, because the name would be a calculation otherwise. The errors for these say so.

use crate::Error;
use super::{file_options::Formats, statement::QueryDialect, walk::walk_mut};
use sqlparser::{
    ast::{self, Ident, ObjectName, ObjectNamePart, SetExpr, VisitorMut},
    tokenizer::{Token, TokenWithSpan, Tokenizer},
};
use std::ops::ControlFlow;

/// What can come after the ending of a file if it's compressed.
const COMPRESSED: [&str; 2] = ["gz", "zst"];

fn is_one_of(token: &Token, names: &[&str]) -> bool {
    matches!(token, Token::Word(word) if names.iter().any(|name| word.value.eq_ignore_ascii_case(name)))
}

/// Whether these tokens go on with the ending of a file, such as `.csv`. So whatever is before them is a name, even if it's a word such as `order`.
pub fn is_ending(tokens: &[TokenWithSpan]) -> bool {
    matches!(tokens, [point, ending, ..] if point.token == Token::Period && matches!(ending.token, Token::Word(_)))
}

/// Makes a single name of each table whose name has several parts. There are no schemas, so it can only be a file.
pub fn join_parts(query: &mut ast::Query) {
    fn joined(names: &[&Ident]) -> Option<Ident> {
        let [first, .., last] = names else { return None };
        let value = names.iter().map(|name| &name.value[..]).collect::<Vec<_>>().join(".");
        Some(Ident { value, quote_style: Some('\''), span: first.span.union(&last.span) })
    }

    struct Join;
    impl VisitorMut for Join {
        type Break = ();

        fn pre_visit_relation(&mut self, ObjectName(parts): &mut ObjectName) -> ControlFlow<()> {
            let names: Option<Vec<&Ident>> = parts.iter().map(ObjectNamePart::as_ident).collect();
            if let Some(name) = names.and_then(|names| joined(&names)) {
                *parts = vec![ObjectNamePart::Identifier(name)];
            }
            ControlFlow::Continue(())
        }

        /// `TABLE orders.parquet`, also as a side of a `UNION`.
        fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
            let mut bodies = vec![&mut *query.body];
            while let Some(body) = bodies.pop() {
                match body {
                    SetExpr::SetOperation { left, right, .. } => bodies.extend([&mut **left, &mut **right]),
                    SetExpr::Table(table) if let ast::Table { table_name: Some(name), schema_name: Some(first) } = &**table => {
                        **table = ast::Table { table_name: joined(&[first, name]), schema_name: None };
                    }
                    _ => {}
                }
            }
            ControlFlow::Continue(())
        }
    }
    _ = walk_mut(query, &mut Join);
}

/// If the syntax of a script is wrong because the name of a file has no quotes, an error that says so.
pub fn without_quotes(sql: &str, formats: Formats) -> Option<Error> {
    let endings: Vec<&str> = formats.iter().flat_map(|format| format.names().endings).copied().collect();
    let mut tokens = vec![];
    // `folder/*.csv` starts a comment that never ends.
    let is_in_comment = Tokenizer::new(&QueryDialect, sql).tokenize_with_location_into_buf(&mut tokens).is_err_and(|error| error.message.contains("comment"));
    let tokens: Vec<Token> = tokens.into_iter().map(|token| token.token).collect();
    let is_space = |token: &Token| matches!(token, Token::Whitespace(_));
    // Its URL can have a password.
    let is_in_attach = |at: usize| tokens[..at].rsplit(|token| *token == Token::SemiColon).next().and_then(|before| before.iter().find(|token| !is_space(token))).is_some_and(|first| is_one_of(first, &["attach"]));
    let is_before = |token: &Token| matches!(token, Token::Word(word) if word.quote_style.is_none()) && is_one_of(token, &["from", "join", "describe", "copy"]);
    let before = tokens.iter().enumerate().filter(|(at, token)| is_before(token) && !is_in_attach(*at));
    before.map(|(at, _)| &tokens[at + 1..]).find_map(|rest| {
        let rest = &rest[rest.iter().take_while(|token| is_space(token)).count()..];
        let ends = |token: &Token| is_space(token) || matches!(token, Token::Comma | Token::LParen | Token::RParen | Token::SemiColon);
        let name = &rest[..rest.iter().position(ends).unwrap_or(rest.len())];
        if is_in_comment && name.len() == rest.len() {
            return Some(Error::StartsComment);
        }
        // The point after a number belongs to it.
        let has_point = |token: &Token| *token == Token::Period || matches!(token, Token::Number(digits, _) if digits.ends_with('.'));
        let is_file = |name: &[Token]| matches!(name, [.., point, ending] if has_point(point) && is_one_of(ending, &endings));
        let is_compressed = matches!(name, [file @ .., point, ending] if has_point(point) && is_one_of(ending, &COMPRESSED) && is_file(file));
        let is_simple = name.iter().all(|token| matches!(token, Token::Word(_) | Token::Period));
        ((is_file(name) || is_compressed) && !is_simple).then(|| Error::NeedsQuotes(name.iter().map(Token::to_string).collect()))
    })
}
