//! `ATTACH 'postgres://localhost/shop' AS shop`, and names of its tables, such as `shop.public.orders`.

use super::{script::Tokens, unsupported};
use crate::{Error, Result};
use extension::Setting;
use sqlparser::{
    ast::{self, Ident, ObjectName, ObjectNamePart, SelectItem, SelectItemQualifiedWildcardKind, TableAlias, TableFactor, VisitorMut},
    tokenizer::{Token, TokenWithSpan},
};
use std::{collections::HashSet, ops::ControlFlow};

/// Makes the tables of something else available under a name.
#[derive(Clone, Debug, PartialEq)]
pub struct Attach {
    pub url: String,
    /// In lowercase.
    pub name: String,
    /// Their names are in lowercase. Nobody has checked them yet.
    pub options: Vec<(String, Setting)>,
}

/// Everything after `ATTACH`. The URL or an option can have a password, so the errors never say what's there. Only names of options are fine.
pub(super) fn parse(mut tokens: Tokens) -> Result<Attach> {
    let without = |what: &str| unsupported(format!("`ATTACH` without {what}. It's written as `ATTACH 'postgres://...' AS shop`"));
    tokens.take("database");
    let url = match tokens.peek().map(|token| token.token.clone()) {
        Some(Token::SingleQuotedString(url)) => url,
        Some(Token::Word(word)) if word.quote_style.is_some() => return without("single quotes around the URL. Double quotes are for names"),
        _ => return without("a URL in single quotes"),
    };
    tokens.skip();
    if !tokens.take("as") {
        return without("`AS` after the URL");
    }
    let Ok(Ident { value: name, .. }) = tokens.name() else { return without("a name after `AS`") };
    let name = name.to_lowercase();
    let mut options = vec![];
    if tokens.take_token(&Token::LParen) {
        loop {
            let Ok(Ident { value: option, .. }) = tokens.name() else { return unsupported("`ATTACH` with an option that has no name") };
            let option = option.to_lowercase();
            let setting = match tokens.peek().map(|token| token.token.clone()) {
                Some(Token::Number(number, _)) if let Ok(number) = number.parse() => Setting::Number(number),
                Some(Token::SingleQuotedString(text)) => Setting::Text(text),
                Some(Token::Word(word)) => word.value.parse().map_or(Setting::Text(word.value), Setting::Bool),
                Some(Token::Comma | Token::RParen) => Setting::Bool(true),
                _ => return unsupported(format!("this value for `{option}` of `ATTACH`. It has to be a constant")),
            };
            if !matches!(tokens.peek().map(|token| &token.token), Some(Token::Comma | Token::RParen)) {
                tokens.skip();
            }
            options.push((option.clone(), setting));
            if tokens.take_token(&Token::RParen) {
                break;
            }
            if !tokens.take_token(&Token::Comma) {
                return unsupported(format!("`ATTACH` without `,` or `)` after the option `{option}`"));
            }
        }
    }
    if tokens.peek().is_some() { unsupported("`ATTACH` with something else after it. Maybe there's no semicolon in between") } else { Ok(Attach { url, name, options }) }
}

/// A better error if a statement can't be read because there's no semicolon before an `ATTACH`. The usual one could show its URL.
pub(super) fn is_missing_semicolon(tokens: &[TokenWithSpan], error: Error) -> Error {
    let words: Vec<&Token> = tokens.iter().map(|token| &token.token).filter(|token| !matches!(token, Token::Whitespace(_))).collect();
    let is = |token: &Token, name: &str| matches!(token, Token::Word(word) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(name));
    let is_quoted = |token: &Token| matches!(token, Token::SingleQuotedString(_)) || matches!(token, Token::Word(word) if word.quote_style.is_some());
    let is_attach = |at: usize| is(words[at], "attach") && words[at + 1..].iter().find(|token| !is(token, "database")).is_some_and(|url| is_quoted(url));
    if (1..words.len()).any(is_attach) { Error::Unsupported("`ATTACH` within another statement. Maybe there's no semicolon before it".into()) } else { error }
}

/// Makes a single name of each table of something that was attached. Without another one, such a table is called by the last part of it, and `shop.public.orders.id` and `public.orders.id` are
/// the same as `orders.id`.
pub(super) fn join_names(query: &mut ast::Query, attached: &HashSet<String>) {
    struct Join<'a> {
        attached: &'a HashSet<String>,
        /// The parts of all names that a query can also use for columns.
        names: Vec<Vec<Ident>>,
    }
    impl VisitorMut for Join<'_> {
        type Break = ();

        fn pre_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
            if let TableFactor::Table { name: ObjectName(parts), alias, args: None, .. } = table
                && let Some([first, .., last]) = parts.iter().map(ObjectNamePart::as_ident).collect::<Option<Vec<_>>>().as_deref()
                && self.attached.contains(&first.value.to_lowercase())
            {
                let names: Vec<&Ident> = parts.iter().filter_map(ObjectNamePart::as_ident).collect();
                let joined = Ident { value: joined(&names), quote_style: Some('"'), span: first.span.union(&last.span) };
                if alias.is_none() {
                    self.names.push(names.into_iter().cloned().collect());
                    *alias = Some(TableAlias { explicit: true, name: (*last).clone(), columns: vec![], at: None });
                }
                *parts = vec![ObjectNamePart::Identifier(joined)];
            }
            ControlFlow::Continue(())
        }
    }
    if !attached.is_empty() {
        let mut join = Join { attached, names: vec![] };
        _ = super::walk::walk_mut(query, &mut join);
        if !join.names.is_empty() {
            _ = super::walk::walk_mut(query, &mut Shorten(&join.names));
        }
    }
}

/// Leaves out everything before the last part of these names if a column comes after it.
struct Shorten<'a>(&'a [Vec<Ident>]);

impl Shorten<'_> {
    /// How many names of a column aren't needed.
    fn unneeded(&self, names: &[&Ident], least_after: usize) -> usize {
        let starts_with = |part: &[Ident]| names.len() >= part.len() + least_after && part.iter().zip(names).all(|(own, name)| own.value.eq_ignore_ascii_case(&name.value));
        let of = |table: &Vec<Ident>| (0..table.len() - 1).find(|from| starts_with(&table[*from..])).map(|from| table.len() - 1 - from);
        self.0.iter().find_map(of).unwrap_or(0)
    }
}

impl VisitorMut for Shorten<'_> {
    type Break = ();

    fn pre_visit_select(&mut self, select: &mut ast::Select) -> ControlFlow<()> {
        for item in &mut select.projection {
            if let SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(ObjectName(parts)), _) = item
                && let Some(names) = parts.iter().map(ObjectNamePart::as_ident).collect::<Option<Vec<_>>>()
            {
                parts.drain(..self.unneeded(&names, 0));
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
        if let ast::Expr::CompoundIdentifier(names) = expr {
            names.drain(..self.unneeded(&names.iter().collect::<Vec<_>>(), 1));
        }
        ControlFlow::Continue(())
    }
}

/// With quotes around the parts that need them, so that they can be told apart again. The first one always has some, because `'shop.csv'` is a file, whatever was attached.
fn joined(names: &[&Ident]) -> String {
    let part = |(number, name): (usize, &&Ident)| {
        let value = if name.quote_style.is_none() || number == 0 { name.value.to_lowercase() } else { name.value.clone() };
        if number == 0 || value.contains(['.', '"']) { format!("\"{}\"", value.replace('"', "\"\"")) } else { value }
    };
    names.iter().enumerate().map(part).collect::<Vec<_>>().join(".")
}

/// The parts of such a name, or none for anything else.
pub fn parts_of_name(name: &str) -> Vec<String> {
    if !name.starts_with('"') {
        return vec![];
    }
    let (mut parts, mut rest) = (vec![], name.chars().peekable());
    while rest.peek().is_some() {
        let mut part = String::new();
        if rest.next_if_eq(&'"').is_some() {
            while let Some(next) = rest.next() {
                if next == '"' && rest.next_if_eq(&'"').is_none() {
                    break;
                }
                part.push(next);
            }
        }
        part.extend(std::iter::from_fn(|| rest.next_if(|next| *next != '.')));
        rest.next();
        parts.push(part);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_keep_their_parts() {
        let quoted = |value: &str| Ident::with_quote('"', value);
        for (names, whole, parts) in [
            (vec![Ident::new("Shop"), Ident::new("public"), Ident::new("Orders")], "\"shop\".public.orders", ["shop", "public", "orders"]),
            (vec![quoted("Shop"), quoted("Public"), quoted("Or.ders")], "\"shop\".Public.\"Or.ders\"", ["shop", "Public", "Or.ders"]),
            (vec![Ident::new("shop"), quoted("a\"b"), quoted("\".\"")], "\"shop\".\"a\"\"b\".\"\"\".\"\"\"", ["shop", "a\"b", "\".\""]),
        ] {
            assert_eq!(joined(&names.iter().collect::<Vec<_>>()), whole);
            assert_eq!(parts_of_name(whole), parts);
        }
        assert!(parts_of_name("shop.csv").is_empty());
    }
}
