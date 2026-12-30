//! `*` in `SELECT`, which can leave out, replace and rename columns, and `COLUMNS`, which stands for several columns within an expression:
//!
//! ```text
//! SELECT * EXCLUDE (a) REPLACE (b + 1 AS b) FROM t     all columns but a, with another b
//! SELECT * LIKE 'x%' FROM t                            those whose names start with x
//! SELECT max(COLUMNS(*)) FROM t                        max(a), max(b) and so on
//! SELECT COLUMNS('^x_(.*)') AS '\1' FROM t             those that match a regular expression, with a part of their names
//! ```
//!
//! Which columns there are is only known once the tables are. For `*`, that's early enough. But an expression with `COLUMNS` becomes several ones, and there can
//! be aggregates or subqueries in it. So they take its place in the syntax tree, and the whole statement is resolved again, as for [aggregates that belong to a
//! query further out](super::outside).

use super::{
    Clauses, Columns, Output, conjuncts,
    depth::in_halves,
    expression::{Scope, constant_text, exact, invalid},
    outside::FindAggregates, pivots, random, summary,
    tables::{TableName, TableScope},
    unsupported,
    walk::{walk, walk_mut},
};
use crate::{Error, Expr, ExprKind, Regex, Result};
use sqlparser::{
    ast::{self, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectNamePart, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Visit, Visitor, VisitorMut, WildcardAdditionalOptions},
    tokenizer::{Location, Token, TokenWithSpan},
};
use std::ops::ControlFlow;

// ---- `*` ----

/// `*` or `t.*`, with what comes after it.
#[derive(Default)]
pub struct Star<'a> {
    /// If it's only about one table.
    pub table: Option<&'a Ident>,
    /// These can have the name of their table in front of them.
    excluded: Vec<(Option<&'a Ident>, &'a Ident)>,
    replaced: Vec<&'a ast::ReplaceSelectElement>,
    renamed: Vec<&'a ast::IdentWithAlias>,
    like: Option<Like>,
}

/// What the names have to be like.
struct Like {
    pattern: Expr,
    ignores_case: bool,
    is_negated: bool,
}

impl Like {
    fn matches(&self, name: &str) -> bool {
        let matches = Expr::like(Expr::text(name.as_bytes()), self.pattern.clone(), Some('\\'), self.ignores_case);
        (matches.kind == ExprKind::Constant(1)) != self.is_negated
    }
}

impl<'a> Star<'a> {
    /// `None` if it's an expression.
    pub fn of(item: &'a SelectItem) -> Result<Option<Self>> {
        match item {
            SelectItem::Wildcard(options) => Star::new(None, options).map(Some),
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), options) => {
                let [ObjectNamePart::Identifier(table)] = &name.0[..] else { return unsupported(item) };
                Star::new(Some(table), options).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// `t.*`
    pub fn of_table(table: &'a Ident) -> Self {
        Star { table: Some(table), ..Star::default() }
    }

    fn new(table: Option<&'a Ident>, options: &'a WildcardAdditionalOptions) -> Result<Self> {
        // With all fields, so that there can't be another one that nobody looks at.
        let WildcardAdditionalOptions { wildcard_token: _, opt_ilike, opt_exclude, opt_except, opt_replace, opt_rename, opt_alias: None } = options else {
            return unsupported(options);
        };
        let excluded = match opt_exclude {
            Some(ast::ExcludeSelectItem::Single(name)) => std::slice::from_ref(name),
            Some(ast::ExcludeSelectItem::Multiple(names)) => names,
            None => &[],
        };
        let excluded = excluded.iter().map(|name| match &name.0[..] {
            [ObjectNamePart::Identifier(name)] => Ok((None, name)),
            [ObjectNamePart::Identifier(table), ObjectNamePart::Identifier(name)] => Ok((Some(table), name)),
            _ => unsupported(options),
        });
        let except = opt_except.iter().flat_map(|except| [&except.first_element].into_iter().chain(&except.additional_elements));
        let star = Star {
            table,
            excluded: excluded.chain(except.map(|name| Ok((None, name)))).collect::<Result<_>>()?,
            replaced: opt_replace.iter().flat_map(|replace| &replace.items).map(|item| &**item).collect(),
            renamed: match opt_rename {
                Some(ast::RenameSelectItem::Single(name)) => vec![name],
                Some(ast::RenameSelectItem::Multiple(names)) => names.iter().collect(),
                None => vec![],
            },
            like: opt_ilike.as_ref().map(|like| without_mark(&like.pattern)),
        };
        let names: Vec<(Option<String>, String)> = star.names().map(|(table, name)| (table.map(|table| table.value.to_lowercase()), name.value.to_lowercase())).collect();
        match (0..names.len()).find(|number| names[..*number].contains(&names[*number])) {
            Some(twice) => unsupported(format!("`{}` twice after `*`", names[twice].1)),
            None => Ok(star),
        }
    }

    /// All that somebody wrote after it.
    fn names(&self) -> impl Iterator<Item = (Option<&'a Ident>, &'a Ident)> {
        let changed = self.replaced.iter().map(|new| &new.column_name).chain(self.renamed.iter().map(|new| &new.ident));
        self.excluded.iter().copied().chain(changed.map(|name| (None, name)))
    }

    /// Whether a column stays.
    pub fn has(&self, table: &TableName, name: &str) -> bool {
        let is_excluded = |(of, excluded): &(Option<&Ident>, &Ident)| is_same(excluded, name) && of.is_none_or(|of| table.is(&of.value));
        !self.excluded.iter().any(is_excluded) && self.like.as_ref().is_none_or(|like| like.matches(name))
    }

    /// Makes sure that nothing was misspelled. These are all columns that there are.
    pub fn check(&self, columns: &[(&TableName, &str)]) -> Result<()> {
        for (of, name) in &self.excluded {
            if !columns.iter().any(|(table, column)| is_same(name, column) && of.is_none_or(|of| table.is(&of.value))) {
                return Err(Error::UnknownColumn(of.map_or(name.value.clone(), |of| format!("{of}.{name}"))));
            }
        }
        let left: Vec<&str> = columns.iter().filter(|(table, column)| self.has(table, column)).map(|(_, column)| *column).collect();
        for (_, name) in self.names().skip(self.excluded.len()) {
            match left.iter().filter(|column| is_same(name, column)).count() {
                0 => return Err(Error::UnknownColumn(name.value.clone())),
                1 => {}
                _ => return Err(Error::AmbiguousName(name.value.clone())),
            }
        }
        if left.is_empty() && self.like.is_some() { unsupported("`* LIKE`, because no column has a name like that") } else { Ok(()) }
    }

    /// What somebody wants in the place of a column.
    pub fn replacement(&self, name: &str) -> Option<&'a ast::ReplaceSelectElement> {
        self.replaced.iter().find(|new| is_same(&new.column_name, name)).copied()
    }

    pub fn new_name(&self, name: &str) -> Option<&'a Ident> {
        self.renamed.iter().find(|new| is_same(&new.ident, name)).map(|new| &new.alias)
    }

    pub fn columns(&self, scope: &mut dyn Scope) -> Result<Columns> {
        let mut columns = scope.all(self)?;
        for column in &mut columns.supported {
            if let Some(new) = self.replacement(&column.name) {
                *column = Output { expr: exact(&new.expr, scope)?, name: new.column_name.value.clone() };
            } else if let Some(new) = self.new_name(&column.name) {
                column.name = new.value.clone();
            }
        }
        Ok(columns)
    }

    /// The same without those that are replaced by something with an aggregate, and without their names.
    pub fn keys(&self, scope: &mut TableScope) -> Result<Vec<Expr>> {
        let Columns { supported, unsupported: others, .. } = scope.all(self)?;
        if let Some(column) = others.first() {
            return unsupported(format!("column `{}`, {}", column.name, column.reason));
        }
        let key = |column: Output| match self.replacement(&column.name) {
            Some(new) if has_aggregate(&new.expr) => None,
            Some(new) => Some(exact(&new.expr, scope)),
            None => Some(Ok(column.expr)),
        };
        supported.into_iter().filter_map(key).collect()
    }
}

fn is_same(name: &Ident, other: &str) -> bool {
    name.value.eq_ignore_ascii_case(other)
}

pub fn has_aggregate(part: &impl Visit) -> bool {
    let mut aggregates = FindAggregates::default();
    _ = walk(part, &mut aggregates);
    !aggregates.found.is_empty()
}

// ---- `* LIKE` ----

/// No pattern has this in it by chance.
const MARK: char = '\0';

/// The parser only knows `* ILIKE`, so for the others, the pattern says what it's for: `* NOT LIKE 'a%'` becomes `* ILIKE 'NOT LIKE\0a%'`.
pub fn with_marked_patterns(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let is_word = |token: &Token, word: &str| matches!(token, Token::Word(other) if other.quote_style.is_none() && other.value.eq_ignore_ascii_case(word));
    // Hardly any query has this.
    let is_star = |at: &usize| tokens[*at].token == Token::Mul && tokens[at + 1..].iter().map(|token| &token.token).find(|token| !matches!(token, Token::Whitespace(_))).is_some_and(|next| ["NOT", "LIKE", "ILIKE"].iter().any(|word| is_word(next, word)));
    let stars: Vec<usize> = (0..tokens.len()).filter(is_star).collect();
    if stars.is_empty() {
        return tokens;
    }
    let (mut result, mut from) = (Vec::with_capacity(tokens.len()), 0);
    for star in stars {
        let mut next = tokens[star + 1..].iter().enumerate().filter(|(_, token)| !matches!(token.token, Token::Whitespace(_)));
        let mut words = vec![];
        let end = loop {
            match next.next() {
                Some((_, TokenWithSpan { token: token @ Token::Word(_), .. })) if words.len() < 2 => words.push(token.to_string().to_uppercase()),
                Some((at, TokenWithSpan { token: Token::SingleQuotedString(pattern), .. })) => break Some((star + 1 + at, pattern)),
                _ => break None,
            }
        };
        let words = words.join(" ");
        if let Some((end, pattern)) = end
            && ["LIKE", "ILIKE", "NOT LIKE", "NOT ILIKE"].contains(&&words[..])
        {
            result.extend_from_slice(&tokens[from..=star]);
            let new = [Token::make_keyword("ILIKE"), Token::SingleQuotedString(format!("{words}{MARK}{pattern}"))];
            result.extend(new.map(|token| TokenWithSpan::new(token, tokens[end].span)));
            from = end + 1;
        }
    }
    result.extend_from_slice(&tokens[from..]);
    result
}

fn without_mark(pattern: &str) -> Like {
    let (words, pattern) = pattern.split_once(MARK).unwrap_or(("ILIKE", pattern));
    Like { pattern: Expr::text(pattern.as_bytes()), ignores_case: words.ends_with("ILIKE"), is_negated: words.starts_with("NOT") }
}

// ---- `COLUMNS` ----

/// A query without `COLUMNS`, for the one whose `SELECT` is at this place.
pub struct Expanded {
    at: Location,
    select: Box<ast::Select>,
    order_by: Option<ast::OrderByKind>,
}

impl Expanded {
    /// The same query with another `SELECT`.
    pub fn new(old: &ast::Select, select: Box<ast::Select>) -> Expanded {
        Expanded { at: place(old), select, order_by: None }
    }

    /// The same if the old one has any order.
    pub fn ordered_by(self, keys: Vec<ast::OrderByExpr>) -> Expanded {
        Expanded { order_by: Some(ast::OrderByKind::Expressions(keys)), ..self }
    }

    pub fn put_into(self, query: &mut ast::Query) {
        struct Put(Option<Expanded>);
        impl VisitorMut for Put {
            type Break = ();

            fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
                let SetExpr::Select(select) = &mut *query.body else { return ControlFlow::Continue(()) };
                let Some(Expanded { select: new, order_by, .. }) = self.0.take_if(|new| new.at == place(select)) else { return ControlFlow::Continue(()) };
                *select = new;
                if let (Some(old), Some(new)) = (&mut query.order_by, order_by) {
                    old.kind = new;
                }
                ControlFlow::Break(())
            }
        }
        _ = walk_mut(query, &mut Put(Some(self)));
    }
}

fn place(select: &ast::Select) -> Location {
    select.select_token.0.span.start
}

/// A column that `COLUMNS` stands for.
pub struct Listed {
    /// How it's called in an expression, or what somebody wants in its place.
    pub expr: ast::Expr,
    pub name: String,
}

/// An expression for one of the columns, and the name that it gets if there's no other one.
type Copied = (ast::Expr, Option<String>);

/// Whether there's a `COLUMNS` anywhere in a statement, or a part of a [pivot](super::pivots) or a [summary](super::summary) that also needs the tables.
pub fn is_in(query: &ast::Query) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if is_columns(expr) || pivots::is_part(expr) || summary::is_call(expr) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    walk(query, &mut Find).is_break()
}

pub fn is_columns(expr: &ast::Expr) -> bool {
    matches!(expr, ast::Expr::Function(function) if function.over.is_none() && function.name.to_string().eq_ignore_ascii_case("columns"))
}

/// Those in an expression, each of them once, but not those in its subqueries.
fn calls(expr: &ast::Expr) -> Vec<ast::Expr> {
    #[derive(Default)]
    struct Calls {
        subqueries: usize,
        found: Vec<ast::Expr>,
    }
    impl Visitor for Calls {
        type Break = ();

        fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
            self.subqueries += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
            self.subqueries -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if self.subqueries == 0 && is_columns(expr) && !self.found.contains(expr) {
                self.found.push(expr.clone());
            }
            ControlFlow::Continue(())
        }
    }
    let mut calls = Calls::default();
    _ = walk(expr, &mut calls);
    calls.found
}

impl Clauses<'_> {
    /// The same query, where every expression with `COLUMNS` is there once for each column. `None` if there's none. In a condition, all of them have to be true.
    pub(super) fn expanded(&self, tables: &TableScope) -> Result<Option<Expanded>> {
        let mut has_any = false;
        let mut copies = |expr: &ast::Expr, alias: Option<&Ident>| -> Result<Vec<Copied>> {
            let calls = calls(expr);
            has_any |= !calls.is_empty();
            match &calls[..] {
                [] => Ok(vec![(expr.clone(), alias.map(|alias| alias.value.clone()))]),
                [call] => copies(expr, call, alias, tables),
                _ => unsupported(format!("`{expr}`, because all `COLUMNS` in an expression have to be the same")),
            }
        };
        let mut select = self.select.clone();
        let mut items = vec![];
        for item in &self.select.projection {
            let (expr, alias) = match item {
                SelectItem::UnnamedExpr(expr) => (expr, None),
                SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias)),
                other => {
                    items.push(other.clone());
                    continue;
                }
            };
            items.extend(copies(expr, alias)?.into_iter().map(|(expr, name)| match name {
                Some(name) => SelectItem::ExprWithAlias { expr, alias: Ident::with_quote('"', name) },
                None => SelectItem::UnnamedExpr(expr),
            }));
        }
        select.projection = items;
        for condition in [&mut select.selection, &mut select.having, &mut select.qualify].into_iter().filter_map(Option::as_mut) {
            let all = conjuncts(condition).into_iter().map(|part| copies(part, None)).collect::<Result<Vec<_>>>()?;
            let nested = |(expr, _): Copied| ast::Expr::Nested(Box::new(expr));
            let all: Vec<ast::Expr> = all.into_iter().flatten().map(nested).collect();
            *condition = in_halves(all.len(), &mut all.into_iter(), &ast::BinaryOperator::And);
        }
        if let ast::GroupByExpr::Expressions(keys, _) = &mut select.group_by {
            let all = keys.iter().map(|key| copies(key, None)).collect::<Result<Vec<_>>>()?;
            *keys = all.into_iter().flatten().map(|(key, _)| key).collect();
        }
        let order_by = match self.order_by {
            Some(ast::OrderByKind::Expressions(keys)) => {
                let mut all = vec![];
                for key in keys {
                    all.extend(copies(&key.expr, None)?.into_iter().map(|(expr, _)| ast::OrderByExpr { expr, ..key.clone() }));
                }
                Some(ast::OrderByKind::Expressions(all))
            }
            other => other.cloned(),
        };
        Ok(has_any.then(|| Expanded { at: place(self.select), select: Box::new(select), order_by }))
    }
}

/// An expression for each of the columns that this call in it stands for.
fn copies(expr: &ast::Expr, call: &ast::Expr, alias: Option<&Ident>, tables: &TableScope) -> Result<Vec<Copied>> {
    struct Replace<'a>(&'a ast::Expr, &'a ast::Expr);
    impl VisitorMut for Replace<'_> {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
            if expr == self.0 {
                *expr = self.1.clone();
            }
            ControlFlow::Continue(())
        }
    }
    let (columns, pattern) = columns_of(call, tables)?;
    let copy = |(number, column): (usize, Listed)| {
        let name = match alias {
            Some(alias) => Some(renamed(&alias.value, &column.name, pattern.as_deref())?),
            // It has this name already.
            None if expr == call && last_name(&column.expr) == Some(&column.name) => None,
            None => Some(column.name),
        };
        let mut copy = expr.clone();
        _ = walk_mut(&mut copy, &mut Replace(call, &column.expr));
        random::as_other_calls(&mut copy, number);
        Ok((copy, name))
    };
    columns.into_iter().enumerate().map(copy).collect()
}

fn last_name(column: &ast::Expr) -> Option<&String> {
    match column {
        ast::Expr::Identifier(name) => Some(&name.value),
        ast::Expr::CompoundIdentifier(names) => names.last().map(|name| &name.value),
        _ => None,
    }
}

/// The columns that a call stands for, and their names.
pub fn columns_in(call: &ast::Expr, tables: &TableScope) -> Result<Vec<(ast::Expr, String)>> {
    Ok(columns_of(call, tables)?.0.into_iter().map(|column| (column.expr, column.name)).collect())
}

/// The columns, and the regular expression if there's one.
fn columns_of(call: &ast::Expr, tables: &TableScope) -> Result<(Vec<Listed>, Option<String>)> {
    let ast::Expr::Function(function) = call else { unreachable!("it's a function") };
    let argument = match &function.args {
        FunctionArguments::List(list) if let [FunctionArg::Unnamed(argument)] = &list.args[..] && call.to_string() == format!("{}({argument})", function.name) => argument,
        _ => return unsupported(call),
    };
    let all = || tables.listed(&Star::default());
    let columns = match argument {
        FunctionArgExpr::Wildcard => all()?,
        FunctionArgExpr::WildcardWithOptions(options) => tables.listed(&Star::new(None, options)?)?,
        FunctionArgExpr::QualifiedWildcard(name) if let [ObjectNamePart::Identifier(table)] = &name.0[..] => tables.listed(&Star { table: Some(table), ..Star::default() })?,
        FunctionArgExpr::Expr(ast::Expr::Array(ast::Array { elem, .. })) if let Some(names) = elem.iter().map(constant_text).collect::<Option<Vec<String>>>() => {
            let mut columns = all()?;
            if let Some(unknown) = names.iter().find(|name| !columns.iter().any(|column| column.name.eq_ignore_ascii_case(name))) {
                return Err(Error::UnknownColumn(unknown.clone()));
            }
            columns.retain(|column| names.iter().any(|name| column.name.eq_ignore_ascii_case(name)));
            columns
        }
        FunctionArgExpr::Expr(expr) if let Some(pattern) = constant_text(expr) => {
            let regex = Regex::matches(&pattern, "").or_else(|reason| invalid(&pattern, reason))?;
            let mut columns = all()?;
            columns.retain(|column| regex.apply(column.name.as_bytes()) == 1);
            return if columns.is_empty() { unsupported(format!("`{call}`, because no column has a name like that")) } else { Ok((columns, Some(pattern))) };
        }
        _ => return unsupported(call),
    };
    if columns.is_empty() { unsupported(format!("`{call}`, because there are no columns")) } else { Ok((columns, None)) }
}

/// The name that an alias stands for: `\0` is the name of the column, and `\1` what the first group of the regular expression matched.
fn renamed(alias: &str, name: &str, pattern: Option<&str>) -> Result<String> {
    let mut parts = alias.split('\\');
    let mut result = parts.next().expect("there's always one").to_string();
    for part in parts {
        let Some(group) = part.chars().next().and_then(|char| char.to_digit(10)) else {
            return unsupported(format!("the name `{alias}`, because `\\` needs the number of a group after it"));
        };
        match (group, pattern) {
            (0, _) => result.push_str(name),
            (_, Some(pattern)) => {
                let regex = Regex::extract(pattern, group as usize, "").or_else(|reason| invalid(pattern, reason))?;
                result.push_str(&String::from_utf8_lossy(&regex.apply_text(name.as_bytes())));
            }
            (_, None) => return unsupported(format!("the name `{alias}` without a regular expression in `COLUMNS`")),
        }
        result.push_str(&part[1..]);
    }
    Ok(result)
}
