//! `ATTACH 'postgres://localhost/shop' AS shop`, and names of its tables, such as `shop.public.orders`.

use super::script::Tokens;
use crate::Result;
use extension::Setting;
use sqlparser::{
    ast::{self, Ident, ObjectName, ObjectNamePart, TableAlias, TableFactor, VisitorMut},
    tokenizer::Token,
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

/// Everything after `ATTACH`.
pub(super) fn parse(mut tokens: Tokens) -> Result<Attach> {
    tokens.take("database");
    let Some(Token::SingleQuotedString(url)) = tokens.peek().map(|token| token.token.clone()) else { return tokens.unexpected("a URL in quotes") };
    tokens.skip();
    tokens.expect("as")?;
    let name = tokens.name()?.value.to_lowercase();
    let mut options = vec![];
    if tokens.take_token(&Token::LParen) {
        loop {
            let option = tokens.name()?.value.to_lowercase();
            let setting = match tokens.peek().map(|token| token.token.clone()) {
                Some(Token::Number(number, _)) if let Ok(number) = number.parse() => Setting::Number(number),
                Some(Token::SingleQuotedString(text)) => Setting::Text(text),
                Some(Token::Word(word)) => word.value.parse().map_or(Setting::Text(word.value), Setting::Bool),
                Some(Token::Comma | Token::RParen) => Setting::Bool(true),
                _ => return tokens.unexpected("a constant"),
            };
            if !matches!(tokens.peek().map(|token| &token.token), Some(Token::Comma | Token::RParen)) {
                tokens.skip();
            }
            options.push((option, setting));
            if tokens.take_token(&Token::RParen) {
                break;
            }
            if !tokens.take_token(&Token::Comma) {
                return tokens.unexpected("`,` or `)`");
            }
        }
    }
    if tokens.peek().is_some() { tokens.unexpected("the end of the statement") } else { Ok(Attach { url, name, options }) }
}

/// Makes a single name of each table of something that was attached. Without another one, such a table is called by the last part of it.
pub(super) fn join_names(query: &mut ast::Query, attached: &HashSet<String>) {
    struct Join<'a>(&'a HashSet<String>);
    impl VisitorMut for Join<'_> {
        type Break = ();

        fn pre_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
            if let TableFactor::Table { name: ObjectName(parts), alias, args: None, .. } = table
                && let Some([first, .., last]) = parts.iter().map(ObjectNamePart::as_ident).collect::<Option<Vec<_>>>().as_deref()
                && self.0.contains(&first.value.to_lowercase())
            {
                let names: Vec<&Ident> = parts.iter().filter_map(ObjectNamePart::as_ident).collect();
                let joined = Ident { value: joined(&names), quote_style: Some('"'), span: first.span.union(&last.span) };
                alias.get_or_insert_with(|| TableAlias { explicit: true, name: (*last).clone(), columns: vec![], at: None });
                *parts = vec![ObjectNamePart::Identifier(joined)];
            }
            ControlFlow::Continue(())
        }
    }
    if !attached.is_empty() {
        _ = super::walk::walk_mut(query, &mut Join(attached));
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
