//! `ATTACH 'postgres://localhost/shop' AS shop`, names of its tables, such as `shop.public.orders`, and queries for it, such as `postgres_query('shop', 'SELECT 1')`.

use super::{expression::constant_text, file_options::named, script::Tokens, unsupported, walk::walk_mut};
use crate::{Error, Result};
use extension::{Asked, Setting};
use sqlparser::{
    ast::{self, FunctionArg, FunctionArgExpr, Ident, ObjectName, ObjectNamePart, SelectItem, SelectItemQualifiedWildcardKind, TableAlias, TableFactor, VisitorMut},
    tokenizer::{Token, TokenWithSpan},
};
use std::{collections::HashSet, fmt, iter::Peekable, ops::ControlFlow, str::Chars};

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

/// Makes a single name of each table of something that was attached, and of each query for it. Without another one, such a table is called by the last part of it, and `shop.public.orders.id` and `public.orders.id` are
/// the same as `orders.id`. The result of a query is called like its function.
pub(super) fn join_names(query: &mut ast::Query, attached: &HashSet<String>, functions: &[&str]) -> Result<()> {
    struct Join<'a> {
        attached: &'a HashSet<String>,
        functions: &'a [&'a str],
        /// The parts of all names that a query can also use for columns.
        names: Vec<Vec<Ident>>,
        error: Option<Error>,
    }
    impl VisitorMut for Join<'_> {
        type Break = ();

        fn pre_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
            match query_of(table, self.attached, self.functions) {
                Ok(Some(query)) => *table = query,
                Ok(None) => {}
                Err(error) => {
                    self.error = Some(error);
                    return ControlFlow::Break(());
                }
            }
            if let TableFactor::Table { name: ObjectName(parts), alias, args: None, .. } = table
                && let Some([first, .., last]) = parts.iter().map(ObjectNamePart::as_ident).collect::<Option<Vec<_>>>().as_deref()
                && self.attached.contains(&first.value.to_lowercase())
            {
                let names: Vec<&Ident> = parts.iter().filter_map(ObjectNamePart::as_ident).collect();
                let in_lowercase = |(number, name): (usize, &&Ident)| if name.quote_style.is_none() || number == 0 { name.value.to_lowercase() } else { name.value.clone() };
                let own: Vec<String> = names.iter().enumerate().map(in_lowercase).collect();
                let joined = Ident { value: joined(own.iter()), quote_style: Some('"'), span: first.span.union(&last.span) };
                if alias.is_none() {
                    self.names.push(names.into_iter().cloned().collect());
                    *alias = Some(TableAlias { explicit: true, name: (*last).clone(), columns: vec![], at: None });
                }
                *parts = vec![ObjectNamePart::Identifier(joined)];
            }
            ControlFlow::Continue(())
        }
    }
    let mut join = Join { attached, functions, names: vec![], error: None };
    _ = walk_mut(query, &mut join);
    if let Some(error) = join.error {
        return Err(error);
    }
    if !join.names.is_empty() {
        _ = walk_mut(query, &mut Shorten(&join.names));
    }
    Ok(())
}

/// The table for `postgres_query('shop', 'SELECT 1')`, if that's one of these functions. Only whoever runs the statement knows what `shop` is, and whether that's the right one for it.
fn query_of(table: &TableFactor, attached: &HashSet<String>, functions: &[&str]) -> Result<Option<TableFactor>> {
    let (name, args, alias) = match table {
        TableFactor::Table { name, args: Some(ast::TableFunctionArgs { args, settings: None }), alias, .. } => (name, args, alias),
        TableFactor::Function { name, args, alias, .. } => (name, args, alias),
        _ => return Ok(None),
    };
    let [ObjectNamePart::Identifier(function)] = &name.0[..] else { return Ok(None) };
    let own = function.value.to_lowercase();
    if !functions.contains(&&own[..]) {
        return Ok(None);
    }
    let text = |arg: &FunctionArg| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) = arg { constant_text(value) } else { None };
    let [Some(source), Some(query)] = &args.iter().map(text).collect::<Vec<_>>()[..] else {
        return unsupported(format!("`{own}` without exactly two constant texts, as in `{own}('shop', 'SELECT 1')`: the name of something that was attached, and a query for it"));
    };
    let source = source.to_lowercase();
    if !attached.contains(&source) {
        return unsupported(format!("`{own}` for `{source}`, because nothing was attached with that name"));
    }
    let name = InSource { source, asked: Asked::Query(query.clone()), function: own.clone(), number: 0 };
    let alias = alias.clone().unwrap_or_else(|| TableAlias { explicit: true, name: Ident::new(own), columns: vec![], at: None });
    named(Ident { value: name.to_string(), quote_style: Some('"'), span: function.span }, alias).map(Some)
}

/// Gives each query for a source another number, because it can return something else in each place of a statement.
pub(super) fn number_queries(query: &mut ast::Query) {
    struct Number(usize);
    impl VisitorMut for Number {
        type Break = ();

        fn pre_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
            if let TableFactor::Table { name: ObjectName(parts), args: None, .. } = table
                && let [ObjectNamePart::Identifier(name)] = &mut parts[..]
                && let Some(mut of) = InSource::of(&name.value)
                && let Asked::Query(_) = of.asked
            {
                self.0 += 1;
                of.number = self.0;
                name.value = of.to_string();
            }
            ControlFlow::Continue(())
        }
    }
    _ = walk_mut(query, &mut Number(0));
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

/// What a statement needs of something that was attached. It's written in place of the name of a table.
#[derive(Clone, Debug, PartialEq)]
pub struct InSource {
    /// What it was attached as.
    pub source: String,
    pub asked: Asked,
    /// For a query: the function that it was given to, and its number in the statement.
    pub function: String,
    pub number: usize,
}

impl fmt::Display for InSource {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let InSource { source, asked, function, number } = self;
        match asked {
            Asked::Query(query) => write!(f, "\"{}\"({function} {number}) {query}", source.replace('"', "\"\"")),
            Asked::Table(parts) => f.write_str(&joined([source].into_iter().chain(parts))),
        }
    }
}

impl InSource {
    /// The opposite. `None` if it's the name of something else.
    pub fn of(name: &str) -> Option<InSource> {
        let mut rest = name.chars().peekable();
        let source = if rest.peek() == Some(&'"') { next_part(&mut rest) } else { return None };
        if rest.next_if_eq(&'(').is_none() {
            rest.next();
            return Some(InSource { source, asked: Asked::Table(parts(rest)), function: String::new(), number: 0 });
        }
        let rest: String = rest.collect();
        let (function, query) = rest.split_once(") ")?;
        let (function, number) = function.split_once(' ')?;
        Some(InSource { source, asked: Asked::Query(query.into()), function: function.into(), number: number.parse().ok()? })
    }
}

/// With quotes around the parts that need them, so that they can be told apart again. The first one always has some, because `'shop.csv'` is a file, whatever was attached.
fn joined<'n>(names: impl Iterator<Item = &'n String>) -> String {
    let part = |(number, name): (usize, &String)| if number == 0 || name.contains(['.', '"', '(']) { format!("\"{}\"", name.replace('"', "\"\"")) } else { name.clone() };
    names.enumerate().map(part).collect::<Vec<_>>().join(".")
}

fn parts(mut names: Peekable<Chars>) -> Vec<String> {
    let mut parts = vec![];
    while names.peek().is_some() {
        parts.push(next_part(&mut names));
        names.next();
    }
    parts
}

/// The next one of them, up to what comes after it.
fn next_part(names: &mut Peekable<Chars>) -> String {
    let mut part = String::new();
    if names.next_if_eq(&'"').is_none() {
        part.extend(std::iter::from_fn(|| names.next_if(|next| *next != '.')));
        return part;
    }
    while let Some(next) = names.next() {
        if next == '"' && names.next_if_eq(&'"').is_none() {
            break;
        }
        part.push(next);
    }
    part
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_keep_their_parts() {
        for (name, whole) in [
            (vec!["shop", "public", "orders"], "\"shop\".public.orders"),
            (vec!["shop", "Public", "Or.ders"], "\"shop\".Public.\"Or.ders\""),
            (vec!["sh\"op", "a\"b", "\".\""], "\"sh\"\"op\".\"a\"\"b\".\"\"\".\"\"\""),
            (vec!["shop", "a(b", "c) d"], "\"shop\".\"a(b\".c) d"),
            (vec!["shop"], "\"shop\""),
        ] {
            let asked = Asked::Table(name[1..].iter().map(ToString::to_string).collect());
            let of = InSource { source: name[0].into(), asked, function: String::new(), number: 0 };
            assert_eq!((of.to_string(), InSource::of(whole)), (whole.into(), Some(of)));
        }
        for query in ["SELECT 1", "", ") \"a\".b (x 2) ", "\n"] {
            let of = InSource { source: "a\"(b".into(), asked: Asked::Query(query.into()), function: "x_query".into(), number: 12 };
            assert_eq!(InSource::of(&of.to_string()), Some(of));
        }
        assert_eq!(InSource::of("shop.csv"), None);
    }
}
