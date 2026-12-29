//! `PIVOT`, which turns values into columns, and `UNPIVOT`, which turns columns into rows. Both forms of each work, the one of DuckDB and the one that most others have:
//!
//! ```text
//! PIVOT t ON year USING sum(x) GROUP BY name                SELECT * FROM t PIVOT (sum(x) FOR year IN (2023, 2024) GROUP BY name)
//! UNPIVOT t ON a, b INTO NAME n VALUE v                     SELECT * FROM t UNPIVOT (v FOR n IN (a, b))
//! ```
//!
//! They become subqueries. If nothing says what the rows are, they are about all other columns:
//!
//! ```text
//! SELECT * EXCLUDE (year, x), sum(x) FILTER (WHERE year = '2023') AS "2023", sum(x) FILTER (WHERE year = '2024') AS "2024" FROM t GROUP BY ALL
//! SELECT * FROM (SELECT * EXCLUDE (a, b), unnest(['a', 'b']) AS n, unnest([a, b]) AS v FROM t) WHERE v IS NOT NULL
//! ```
//!
//! Without a list of values, nobody knows yet which columns there are. So a query for the list has to run before everything else, and then the statement is resolved again. Until then, the
//! subquery only has all parts as items with [names of their own](VALUE). The same goes for `COLUMNS` in `UNPIVOT`, where only the tables have to be known.

use super::{
    Clauses,
    expression::{constant_text, is_aggregate},
    lists,
    star::{self, Expanded},
    statement::{parsed, tokenized, with_syntax},
    subqueries::Around,
    tables::TableScope,
    unsupported,
    walk::{walk, walk_mut},
};
use crate::{Error, ExprKind, Result};
use sqlparser::{
    ast::{self, BinaryOperator, Expr, ExprWithAlias, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, Ident, NullInclusion, Select, SelectItem, SetExpr, TableAlias, TableFactor, Visitor, VisitorMut},
    keywords::Keyword,
    tokenizer::{Location, Token, TokenWithSpan},
};
use std::ops::{ControlFlow, Range};

/// Names of functions that hold the parts of a pivot. Nobody can write them by accident. The first one has something that's calculated for each cell.
const VALUE: &str = "a value of the pivot";
/// What its columns are about, and then the values that get one, if there's a list.
const COLUMN: &str = "a column of the pivot";
/// A value with another name.
const NAMED: &str = "a name in the pivot";
/// What its rows are about.
const ROWS: &str = "the rows of the pivot";
/// In place of null in all cells.
const OTHERWISE: &str = "nothing in the pivot";
/// The columns that become rows, together with the names of the results.
const UNPIVOTED: &str = "the columns to unpivot";

/// With more columns than that, it's most likely a mistake.
const MOST_COLUMNS: usize = 2000;

// ---- As tokens ----

/// All words that can come after a pivot in DuckDB's form.
const AFTER: [Keyword; 7] = [Keyword::ORDER, Keyword::LIMIT, Keyword::OFFSET, Keyword::FETCH, Keyword::UNION, Keyword::EXCEPT, Keyword::INTERSECT];

/// The parser only knows the simple cases of the second form. So the parts of a pivot become calls of functions with names of their own, and DuckDB's form becomes the other one.
pub fn with_marked_parts(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let has_any = tokens.iter().any(|token| is_pivot(&token.token) || is_unpivot(&token.token));
    if has_any { Marking(tokens).all() } else { tokens }
}

fn is_name(token: &Token, names: &[&str]) -> bool {
    matches!(token, Token::Word(word) if word.quote_style.is_none() && names.iter().any(|name| word.value.eq_ignore_ascii_case(name)))
}

fn is_pivot(token: &Token) -> bool {
    is_name(token, &["PIVOT", "PIVOT_WIDER"])
}

fn is_unpivot(token: &Token) -> bool {
    is_name(token, &["UNPIVOT", "PIVOT_LONGER"])
}

struct Marking(Vec<TokenWithSpan>);

/// Several tokens in a row.
type Part = Range<usize>;

impl Marking {
    fn all(self) -> Vec<TokenWithSpan> {
        let Marking(tokens) = &self;
        let mut result = vec![];
        let mut at = 0;
        while at < tokens.len() {
            match self.pivot(at) {
                Some((new, end)) => {
                    let span = tokens[at].span;
                    // What's in there can have others.
                    result.extend(with_marked_parts(new.into_iter().map(|token| TokenWithSpan::new(token, span)).collect()));
                    at = end;
                }
                None => {
                    result.push(tokens[at].clone());
                    at += 1;
                }
            }
        }
        result
    }

    /// What takes the place of the one that starts here, and where it ends.
    fn pivot(&self, at: usize) -> Option<(Vec<Token>, usize)> {
        let token = &self.0[at].token;
        let next = self.after(at)?;
        if is_pivot(token) {
            return self.short_pivot(at, next).or_else(|| self.long_pivot(next));
        }
        is_unpivot(token).then(|| self.short_unpivot(at, next)).flatten()
    }

    fn token(&self, at: usize) -> &Token {
        &self.0[at].token
    }

    fn is(&self, at: usize, keyword: Keyword) -> bool {
        matches!(self.token(at), Token::Word(word) if word.quote_style.is_none() && word.keyword == keyword)
    }

    fn after(&self, at: usize) -> Option<usize> {
        (at + 1..self.0.len()).find(|at| !matches!(self.token(*at), Token::Whitespace(_)))
    }

    fn before(&self, at: usize) -> Option<usize> {
        (0..at).rev().find(|at| !matches!(self.token(*at), Token::Whitespace(_)))
    }

    /// The first token of a part that's outside of its brackets and that fits, or the end.
    fn find(&self, part: Part, fits: impl Fn(usize) -> bool) -> usize {
        let mut depth = 0;
        for at in part.clone() {
            match self.token(at) {
                _ if depth == 0 && fits(at) => return at,
                Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
                Token::RParen | Token::RBracket | Token::RBrace if depth == 0 => return at,
                Token::RParen | Token::RBracket | Token::RBrace => depth -= 1,
                _ => {}
            }
        }
        part.end
    }

    /// Without spaces at both ends.
    fn trimmed(&self, part: Part) -> Part {
        let is_space = |at: &usize| matches!(self.token(*at), Token::Whitespace(_));
        let start = part.clone().find(|at| !is_space(at)).unwrap_or(part.end);
        start..part.rev().find(|at| !is_space(at)).map_or(start, |last| (last + 1).max(start))
    }

    /// The parts between commas. None if there's nothing.
    fn items(&self, part: Part) -> Vec<Part> {
        let mut items = vec![];
        let mut start = part.start;
        while start < part.end {
            let end = self.find(start..part.end, |at| *self.token(at) == Token::Comma);
            items.push(self.trimmed(start..end));
            start = end + 1;
        }
        items.into_iter().filter(|item| !item.is_empty()).collect()
    }

    /// What's within the brackets that start here, and where they end.
    fn in_brackets(&self, at: usize) -> Option<(Part, usize)> {
        if *self.token(at) != Token::LParen {
            return None;
        }
        let end = self.find(at + 1..self.0.len(), |_| false);
        (end < self.0.len()).then_some((at + 1..end, end + 1))
    }

    fn copied(&self, part: Part) -> impl Iterator<Item = Token> {
        self.0[part].iter().map(|token| token.token.clone())
    }

    /// An item without the name that it gets, and that name.
    fn named(&self, item: Part) -> (Part, Option<Ident>) {
        let Some(last) = item.clone().last() else { return (item, None) };
        let Token::Word(word) = self.token(last) else { return (item, None) };
        let name = Ident { value: word.value.clone(), quote_style: word.quote_style, span: self.0[last].span };
        let is_free = word.quote_style.is_some() || word.keyword == Keyword::NoKeyword;
        match self.before(last).filter(|before| *before >= item.start) {
            Some(before) if self.is(before, Keyword::AS) => (self.trimmed(item.start..before), Some(name)),
            // Right after a value or a bracket, it can only be a name.
            Some(before) if is_free && matches!(self.token(before), Token::RParen | Token::SingleQuotedString(_) | Token::Number(..)) => (self.trimmed(item.start..last), Some(name)),
            _ => (item, None),
        }
    }

    /// What's calculated for each cell.
    fn values(&self, part: Part) -> Vec<Vec<Token>> {
        let value = |item: Part| {
            let (value, name) = self.named(item);
            let name = name.map(|name| [Token::make_keyword("AS"), Token::make_word(&name.value, Some('"'))]);
            call(VALUE, vec![self.copied(value).collect()]).into_iter().chain(name.into_iter().flatten()).collect()
        };
        self.items(part).into_iter().map(value).collect()
    }

    /// What the columns are about, and which values get one. `None` if these are all that there are.
    fn column(&self, of: Part, values: Option<Part>) -> Vec<Token> {
        let value = |item: Part| match self.named(item) {
            (value, Some(name)) => call(NAMED, vec![self.copied(value).collect(), vec![Token::SingleQuotedString(name.value)]]),
            (value, None) => self.copied(value).collect(),
        };
        let has_all = |values: &Part| values.clone().next().is_some_and(|first| self.is(first, Keyword::ANY));
        // `IN (SELECT ...)`
        let is_query = |values: &Part| [Keyword::SELECT, Keyword::WITH, Keyword::FROM, Keyword::VALUES].iter().any(|word| self.is(values.start, *word));
        let values = values.map(|values| self.trimmed(values)).filter(|values| !values.is_empty() && !has_all(values)).map_or(vec![], |values| match is_query(&values) {
            true => vec![in_brackets(vec![self.copied(values).collect()])],
            false => self.items(values).into_iter().map(value).collect(),
        });
        call(COLUMN, [vec![self.copied(self.trimmed(of)).collect()], values].concat())
    }

    /// `PIVOT (sum(x) FOR year IN (2023, 2024) GROUP BY name)`, starting at the bracket.
    fn long_pivot(&self, at: usize) -> Option<(Vec<Token>, usize)> {
        let (inner, end) = self.in_brackets(at)?;
        if is_name_of(self.token(self.trimmed(inner.clone()).start), VALUE) {
            // It has its marks already.
            return None;
        }
        let mut start = self.find(inner.clone(), |at| self.is(at, Keyword::FOR));
        let mut parts = self.values(inner.start..start);
        start += 1;
        while start < inner.end && !self.is(start, Keyword::GROUP) && !self.is(start, Keyword::DEFAULT) {
            let word = self.find(start..inner.end, |at| self.is(at, Keyword::IN));
            let (values, after) = self.in_brackets(self.after(word)?)?;
            parts.push(self.column(start..word, Some(values)));
            start = self.trimmed(after..inner.end).start;
        }
        if start < inner.end && self.is(start, Keyword::DEFAULT) {
            // `DEFAULT ON NULL (0)`
            let (value, after) = self.in_brackets(self.after(self.after(self.after(start)?)?)?)?;
            parts.push(call(OTHERWISE, vec![self.copied(value).collect()]));
            start = self.trimmed(after..inner.end).start;
        }
        if start < inner.end {
            parts.push(self.rows(start..inner.end)?);
        }
        let has_column = parts.iter().any(|part| is_name_of(&part[0], COLUMN));
        has_column.then(|| ([vec![Token::make_keyword("PIVOT")], in_marks(parts)].concat(), end))
    }

    /// `GROUP BY a, b`
    fn rows(&self, part: Part) -> Option<Vec<Token>> {
        let by = self.after(part.start).filter(|by| self.is(part.start, Keyword::GROUP) && self.is(*by, Keyword::BY))?;
        Some(call(ROWS, self.items(by + 1..part.end).into_iter().map(|key| self.copied(key).collect()).collect()))
    }

    /// In DuckDB's form, the table, and where it's followed by `ON`, if this is where a query can start.
    fn table(&self, at: usize, next: usize) -> Option<(Part, usize)> {
        let starts = self.before(at).is_none_or(|before| matches!(self.token(before), Token::LParen | Token::RParen | Token::SemiColon) || AFTER.iter().any(|word| self.is(before, *word)) || self.is(before, Keyword::ALL));
        let on = self.find(next..self.0.len(), |at| self.is(at, Keyword::ON) || *self.token(at) == Token::SemiColon);
        // Otherwise, it could be the other form, with a join after it.
        let is_table = *self.token(next) != Token::LParen || self.in_brackets(next).and_then(|(_, end)| self.after(end - 1)) == Some(on);
        let is_on = starts && is_table && on < self.0.len() && self.is(on, Keyword::ON);
        is_on.then(|| (self.trimmed(next..on), on))
    }

    /// Where this query ends, and where something else of it starts before that.
    fn ends(&self, from: usize) -> (usize, usize) {
        let end = self.find(from..self.0.len(), |at| *self.token(at) == Token::SemiColon);
        (self.find(from..end, |at| AFTER.iter().any(|word| self.is(at, *word))), end)
    }

    /// `PIVOT t ON year IN (2023), kind USING sum(x) AS total GROUP BY name ORDER BY name`
    fn short_pivot(&self, at: usize, next: usize) -> Option<(Vec<Token>, usize)> {
        let (table, on) = self.table(at, next)?;
        let (rest, _) = self.ends(on);
        let group = self.find(on..rest, |at| self.is(at, Keyword::GROUP));
        let using = self.find(on..group, |at| self.is(at, Keyword::USING));
        let mut parts = if using < group { self.values(using + 1..group) } else { vec![call(VALUE, vec![call("count", vec![vec![Token::Mul]])])] };
        for item in self.items(on + 1..using) {
            let word = self.find(item.clone(), |at| self.is(at, Keyword::IN));
            let values = if word < item.end { Some(self.in_brackets(self.after(word)?)?.0) } else { None };
            parts.push(self.column(item.start..word, values));
        }
        if group < rest {
            parts.push(self.rows(group..rest)?);
        }
        let start = ["SELECT", "*", "FROM"].map(|word| if word == "*" { Token::Mul } else { Token::make_keyword(word) });
        Some(([start.to_vec(), self.copied(table).collect(), vec![Token::make_keyword("PIVOT")], in_marks(parts)].concat(), rest))
    }

    /// `UNPIVOT t ON a, b INTO NAME n VALUE v ORDER BY n`
    fn short_unpivot(&self, at: usize, next: usize) -> Option<(Vec<Token>, usize)> {
        let (table, on) = self.table(at, next)?;
        let (rest, _) = self.ends(on);
        let into = self.find(on..rest, |at| self.is(at, Keyword::INTO));
        let value = self.find(into..rest, |at| is_name(self.token(at), &["VALUE"]));
        let name = if into < rest { self.trimmed(self.after(self.after(into)?)?..value) } else { 0..0 };
        let word = |part: Part, other: &str| if part.is_empty() { vec![Token::make_word(other, None)] } else { self.copied(part).collect() };
        // Several of them need brackets.
        let values: Vec<Vec<Token>> = self.items((value + 1).min(rest)..rest).into_iter().map(|value| self.copied(value).collect()).collect();
        let values = if values.len() > 1 { in_brackets(values) } else { values.into_iter().next().unwrap_or_else(|| word(0..0, "value")) };
        let column = |item: Part| match &self.0[item.clone()] {
            [TokenWithSpan { token: Token::Mul, .. }] => call("COLUMNS", vec![vec![Token::Mul]]),
            _ => self.copied(item).collect(),
        };
        let columns = self.items(on + 1..into).into_iter().map(column).collect();
        let keyword = |word: &str| vec![Token::make_keyword(word)];
        let inner = [values, keyword("FOR"), word(name, "name"), keyword("IN"), in_brackets(columns)].concat();
        Some(([keyword("SELECT"), vec![Token::Mul], keyword("FROM"), self.copied(table).collect(), keyword("UNPIVOT"), in_brackets(vec![inner])].concat(), rest))
    }
}

/// With commas in between.
fn in_brackets(parts: Vec<Vec<Token>>) -> Vec<Token> {
    let mut tokens = vec![Token::LParen];
    for (number, part) in parts.into_iter().enumerate() {
        tokens.extend((number > 0).then_some(Token::Comma));
        tokens.extend(part);
    }
    tokens.push(Token::RParen);
    // Some words would stick together otherwise.
    let space = Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
    tokens.into_iter().flat_map(|token| [token, space.clone()]).collect()
}

fn call(name: &str, arguments: Vec<Vec<Token>>) -> Vec<Token> {
    let name = Token::make_word(name, if name.contains(' ') { Some('"') } else { None });
    [vec![name], in_brackets(arguments)].concat()
}

fn is_name_of(token: &Token, name: &str) -> bool {
    matches!(token, Token::Word(word) if word.value == name)
}

/// All parts as if they were aggregates, because the parser needs something after them.
fn in_marks(parts: Vec<Vec<Token>>) -> Vec<Token> {
    let mut tokens = in_brackets(parts);
    while tokens.last().is_some_and(|token| *token != Token::RParen) {
        tokens.pop();
    }
    tokens.pop();
    let rest = ["FOR", "x", "IN", "(", "ANY", ")", ")"].map(|word| match word {
        "(" => Token::LParen,
        ")" => Token::RParen,
        word => Token::make_word(word, None),
    });
    tokens.extend(rest);
    tokens
}

// ---- As a subquery ----

/// Replaces a pivot by a subquery, as far as that's possible without knowing the tables. `next` returns a place that nothing else has.
pub fn as_subquery(table: &mut TableFactor, next: &mut dyn FnMut() -> Location) {
    let (query, alias) = match table {
        TableFactor::Pivot { table, aggregate_functions, alias, .. } => (pivoted(table, aggregate_functions, next), alias.take()),
        TableFactor::Unpivot { table, value, name, columns, null_inclusion, alias } => {
            let keeps_nulls = matches!(null_inclusion, Some(NullInclusion::IncludeNulls));
            (unpivoted(table, value, name, columns, keeps_nulls, next), alias.take())
        }
        _ => return,
    };
    let alias = alias.map(|alias: TableAlias| TableAlias { explicit: true, ..alias });
    *table = TableFactor::Derived { lateral: false, subquery: query, alias, sample: None };
}

fn selected(next: &mut dyn FnMut() -> Location, from: TableFactor, items: Vec<SelectItem>) -> Box<ast::Query> {
    let mut query = parsed("SELECT 1 FROM t");
    let select = select_of(&mut query);
    select.select_token.0.span.start = next();
    select.projection = items;
    select.from[0].relation = from;
    query
}

fn select_of(query: &mut ast::Query) -> &mut Select {
    let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
    select
}

fn call_of<'a>(expr: &'a Expr, name: &str) -> Option<Vec<&'a Expr>> {
    let Expr::Function(function) = expr else { return None };
    let FunctionArguments::List(list) = &function.args else { return None };
    let argument = |argument: &'a FunctionArg| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = argument { Some(expr) } else { None };
    (function.name.to_string().trim_matches('"') == name).then(|| list.args.iter().map(argument).collect::<Option<_>>()).flatten()
}

/// The subquery for a pivot. It still has the parts as they are, and [`Clauses::pivoted`] does the rest.
fn pivoted(table: &TableFactor, parts: &[ExprWithAlias], next: &mut dyn FnMut() -> Location) -> Box<ast::Query> {
    let mut items: Vec<SelectItem> = vec![];
    for ExprWithAlias { expr, alias } in parts {
        let expr = match call_of(expr, COLUMN).as_deref() {
            // The list of values, in their order, as texts.
            Some([column]) => with_argument(expr, all_values(column, table.clone(), next)),
            // What a subquery returns, which has a single column.
            Some([_, Expr::Subquery(query)]) => {
                let from = TableFactor::Derived { lateral: false, subquery: query.clone(), alias: None, sample: None };
                let mut only = expr.clone();
                arguments_of(&mut only).truncate(1);
                with_argument(&only, all_values(&expression("COLUMNS(*)"), from, next))
            }
            _ => expr.clone(),
        };
        items.push(match alias {
            Some(alias) => SelectItem::ExprWithAlias { expr, alias: alias.clone() },
            None => SelectItem::UnnamedExpr(expr),
        });
    }
    selected(next, table.clone(), items)
}

fn arguments_of(call: &mut Expr) -> &mut Vec<FunctionArg> {
    let Expr::Function(ast::Function { args: FunctionArguments::List(list), .. }) = call else { unreachable!("it's a function") };
    &mut list.args
}

/// The same call with one more argument, which is a subquery.
fn with_argument(call: &Expr, query: Box<ast::Query>) -> Expr {
    let mut call = call.clone();
    arguments_of(&mut call).push(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Subquery(query))));
    call
}

/// `SELECT array_agg(name ORDER BY value) FROM (SELECT DISTINCT value, value::VARCHAR AS name FROM t)`
fn all_values(value: &Expr, table: TableFactor, next: &mut dyn FnMut() -> Location) -> Box<ast::Query> {
    let named = |expr: Expr, name: &str| SelectItem::ExprWithAlias { expr, alias: Ident::new(name) };
    let mut all = selected(next, table, vec![named(value.clone(), "value")]);
    select_of(&mut all).distinct = Some(ast::Distinct::Distinct);
    let from = TableFactor::Derived { lateral: false, subquery: all, alias: None, sample: None };
    let mut list = selected(next, from, vec![SelectItem::UnnamedExpr(expression("array_agg(value::VARCHAR ORDER BY value)"))]);
    select_of(&mut list).selection = Some(expression("value IS NOT NULL"));
    list
}

fn expression(sql: &str) -> Expr {
    let SetExpr::Select(mut select) = *tokenized(&format!("SELECT {sql}")).and_then(with_syntax).expect("it's valid").body else { unreachable!("it's a `SELECT`") };
    let Some(SelectItem::UnnamedExpr(expr)) = select.projection.pop() else { unreachable!("it has one item") };
    expr
}

/// Whether some items still have to be replaced.
pub fn is_part(expr: &Expr) -> bool {
    [VALUE, COLUMN, UNPIVOTED].iter().any(|name| call_of(expr, name).is_some())
}

/// A value that gets a column.
struct Cell {
    condition: Expr,
    name: String,
}

impl Clauses<'_> {
    /// If this is the subquery of a pivot, what it is now that the tables are known. If the values aren't, they have to be found first.
    pub(super) fn pivoted(&self, tables: &TableScope, around: Around) -> Result<Option<Expanded>> {
        let items = || self.select.projection.iter().filter_map(|item| match item {
            SelectItem::UnnamedExpr(expr) => Some((expr, None)),
            SelectItem::ExprWithAlias { expr, alias } => Some((expr, Some(alias))),
            _ => None,
        });
        let select = if let Some(parts) = items().find_map(|(expr, _)| call_of(expr, UNPIVOTED)) {
            self.unpivoted(&parts, tables)?
        } else if items().any(|(expr, _)| call_of(expr, COLUMN).is_some()) {
            self.pivot_of(&items().collect::<Vec<_>>(), around)?
        } else {
            return Ok(None);
        };
        Ok(Some(Expanded::new(self.select, Box::new(select))))
    }

    fn pivot_of(&self, items: &[(&Expr, Option<&Ident>)], around: Around) -> Result<Select> {
        let parts = |name: &'static str| items.iter().filter_map(move |(expr, alias)| Some((call_of(expr, name)?, *alias)));
        let mut cells = vec![Cell { condition: expression("true"), name: String::new() }];
        for (column, _) in parts(COLUMN) {
            let own = cells_of(&column, around)?;
            if cells.len() * own.len() > MOST_COLUMNS {
                return unsupported(format!("a `PIVOT` with more than {MOST_COLUMNS} columns, here for the values of `{}`", column[0]));
            }
            // All combinations of them.
            let both = |first: &Cell, second: &Cell| match &first.name[..] {
                "" => Cell { condition: second.condition.clone(), name: second.name.clone() },
                name => Cell { condition: and(first.condition.clone(), second.condition.clone()), name: format!("{name}_{}", second.name) },
            };
            cells = cells.iter().flat_map(|first| own.iter().map(|second| both(first, second)).collect::<Vec<_>>()).collect();
        }
        let values: Vec<_> = parts(VALUE).collect();
        let otherwise = parts(OTHERWISE).next().map(|(value, _)| value[0].clone());
        let mut select = self.select.clone();
        let rows = parts(ROWS).next().map(|(keys, _)| keys);
        let (mut projection, group_by) = match &rows {
            Some(keys) => {
                let keys: Vec<Expr> = keys.iter().map(|key| (*key).clone()).collect();
                (keys.iter().cloned().map(SelectItem::UnnamedExpr).collect(), GroupByExpr::Expressions(keys, vec![]))
            }
            None => {
                let used: Vec<&Expr> = values.iter().map(|(value, _)| value[0]).chain(parts(COLUMN).map(|(column, _)| column[0])).collect();
                (vec![star_without(&names_in(&used))], GroupByExpr::All(vec![]))
            }
        };
        for cell in &cells {
            for (value, alias) in &values {
                let name = match alias {
                    Some(alias) => format!("{}_{}", cell.name, alias.value),
                    None if values.len() > 1 => format!("{}_{}", cell.name, value[0]),
                    None => cell.name.clone(),
                };
                let mut expr = value[0].clone();
                if !filter_aggregates(&mut expr, &cell.condition) {
                    return unsupported(format!("`{expr}` in a `PIVOT`, because it isn't an aggregate"));
                }
                if let Some(otherwise) = &otherwise {
                    let mut call = expression("coalesce(1, 1)");
                    let arguments = [expr, otherwise.clone()].map(|argument| FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)));
                    *arguments_of(&mut call) = arguments.into();
                    expr = call;
                }
                projection.push(SelectItem::ExprWithAlias { expr, alias: Ident::with_quote('"', name) });
            }
        }
        (select.projection, select.group_by) = (projection, group_by);
        Ok(select)
    }

    fn unpivoted(&self, parts: &[&Expr], tables: &TableScope) -> Result<Select> {
        let [Expr::Tuple(names), columns @ ..] = parts else { unreachable!("the names come first") };
        let names: Vec<String> = names.iter().filter_map(constant_text).collect();
        let (name, values) = names.split_first().expect("there's a name for the names");
        // Each row has a name, and a column for each of the values.
        let mut rows: Vec<(String, Vec<Expr>)> = vec![];
        for column in columns {
            let (column, alias) = match call_of(column, NAMED).as_deref() {
                Some([column, alias]) => ((*column).clone(), constant_text(alias)),
                _ => ((*column).clone(), None),
            };
            match &column {
                Expr::Tuple(columns) => {
                    let name = alias.unwrap_or_else(|| columns.iter().map(name_of).collect::<Vec<_>>().join("_"));
                    rows.push((name, columns.clone()));
                }
                _ if star::is_columns(&column) => rows.extend(star::columns_in(&column, tables)?.into_iter().map(|(expr, name)| (name, vec![expr]))),
                _ => rows.push((alias.unwrap_or_else(|| name_of(&column)), vec![column])),
            }
        }
        if let Some((name, columns)) = rows.iter().find(|(_, columns)| columns.len() != values.len()) {
            return unsupported(format!("an `UNPIVOT` with {} columns for {} values, for `{name}`", columns.len(), values.len()));
        }
        let used: Vec<&Expr> = rows.iter().flat_map(|(_, columns)| columns).collect();
        let array = |elem: Vec<Expr>| Expr::Array(ast::Array { elem, named: true });
        let unnested = |list: Expr, name: &str| {
            let mut call = expression("unnest(1)");
            *arguments_of(&mut call) = vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(list))];
            SelectItem::ExprWithAlias { expr: call, alias: Ident::with_quote('"', name) }
        };
        let mut projection = vec![star_without(&names_in(&used))];
        projection.push(unnested(array(rows.iter().map(|(name, _)| text(name)).collect()), name));
        for (number, name) in values.iter().enumerate() {
            projection.push(unnested(array(rows.iter().map(|(_, columns)| columns[number].clone()).collect()), name));
        }
        let mut select = self.select.clone();
        select.projection = projection;
        Ok(select)
    }
}

fn text(text: &str) -> Expr {
    Expr::value(ast::Value::SingleQuotedString(text.into()))
}

/// What a column is called.
fn name_of(column: &Expr) -> String {
    match column {
        Expr::Identifier(name) => name.value.clone(),
        Expr::CompoundIdentifier(names) => names.last().map_or(String::new(), |name| name.value.clone()),
        other => other.to_string(),
    }
}

/// The values that get a column.
fn cells_of(column: &[&Expr], around: Around) -> Result<Vec<Cell>> {
    let (column, values) = column.split_first().expect("it's about something");
    let is = |value: Expr| {
        let is_null = matches!(&value, Expr::Value(value) if value.value == ast::Value::Null);
        let column = Box::new(Expr::Nested(Box::new((*column).clone())));
        if is_null { Expr::IsNull(column) } else { Expr::BinaryOp { left: column, op: BinaryOperator::Eq, right: Box::new(value) } }
    };
    if let [Expr::Subquery(query)] = values {
        let Some(list) = around.context.known_or_first(query, around.named)? else {
            // Nobody sees that, because the list comes first.
            return Err(Error::Unsupported("a `PIVOT` before its values are known".into()));
        };
        // Without any rows, there's no list.
        let names = lists::known_values(&list, usize::MAX).unwrap_or_default();
        let name = |name: crate::Expr| if let ExprKind::Text(name) = name.kind { String::from_utf8_lossy(name.bytes()).into_owned() } else { unreachable!("they are texts") };
        // As for any constant in quotes, a text next to a number or a date is one.
        return Ok(names.into_iter().map(name).map(|name| Cell { condition: is(text(&name)), name }).collect());
    }
    let cell = |value: &&Expr| match call_of(value, NAMED).as_deref() {
        Some([value, name]) => Cell { condition: is((*value).clone()), name: constant_text(name).expect("it's a text") },
        _ => Cell { condition: is((*value).clone()), name: constant_text(value).unwrap_or_else(|| value.to_string()) },
    };
    Ok(values.iter().map(cell).collect())
}

fn and(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op: BinaryOperator::And, right: Box::new(right) }
}

/// The names of all columns in some expressions, each of them once.
fn names_in(exprs: &[&Expr]) -> Vec<String> {
    #[derive(Default)]
    struct Names(Vec<String>);
    impl Visitor for Names {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                let name = name_of(expr);
                if !self.0.iter().any(|other| other.eq_ignore_ascii_case(&name)) {
                    self.0.push(name);
                }
            }
            ControlFlow::Continue(())
        }
    }
    let mut names = Names::default();
    exprs.iter().for_each(|expr| _ = walk(*expr, &mut names));
    names.0
}

/// `* EXCLUDE (a, b)`
fn star_without(names: &[String]) -> SelectItem {
    let names = names.iter().map(|name| Ident::with_quote('"', name.clone())).collect::<Vec<_>>();
    let exclude = (!names.is_empty()).then(|| ast::ExcludeSelectItem::Multiple(names.into_iter().map(|name| vec![name].into()).collect()));
    SelectItem::Wildcard(ast::WildcardAdditionalOptions { opt_exclude: exclude, ..Default::default() })
}

/// Adds a condition to all aggregates of an expression. Returns whether there are any.
fn filter_aggregates(expr: &mut Expr, condition: &Expr) -> bool {
    struct Add<'a>(&'a Expr, usize);
    impl VisitorMut for Add<'_> {
        type Break = ();

        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if let Expr::Function(function) = expr
                && is_aggregate(function)
            {
                self.1 += 1;
                function.filter = Some(Box::new(match function.filter.take() {
                    Some(own) => and(Expr::Nested(own), self.0.clone()),
                    None => self.0.clone(),
                }));
            }
            ControlFlow::Continue(())
        }
    }
    let mut add = Add(condition, 0);
    _ = walk_mut(expr, &mut add);
    add.1 > 0
}

/// The subquery for an unpivot, whose inner one still has all columns in a single item.
fn unpivoted(table: &TableFactor, value: &Expr, name: &Ident, columns: &[ExprWithAlias], keeps_nulls: bool, next: &mut dyn FnMut() -> Location) -> Box<ast::Query> {
    let values: Vec<String> = if let Expr::Tuple(values) = value { values.iter().map(name_of).collect() } else { vec![name_of(value)] };
    let argument = |expr: Expr| FunctionArg::Unnamed(FunctionArgExpr::Expr(expr));
    let with_name = |ExprWithAlias { expr, alias }: &ExprWithAlias| match alias {
        Some(alias) => {
            let mut call = expression("f(1)");
            *arguments_of(&mut call) = vec![argument(expr.clone()), argument(text(&alias.value))];
            renamed(call, NAMED)
        }
        None => expr.clone(),
    };
    let mut call = expression("f(1)");
    let names = [&name.value].into_iter().chain(&values).map(|name| text(name)).collect();
    *arguments_of(&mut call) = [Expr::Tuple(names)].into_iter().chain(columns.iter().map(with_name)).map(argument).collect();
    let inner = selected(next, table.clone(), vec![SelectItem::UnnamedExpr(renamed(call, UNPIVOTED))]);
    let from = TableFactor::Derived { lateral: false, subquery: inner, alias: None, sample: None };
    let mut query = selected(next, from, vec![star_without(&[])]);
    if !keeps_nulls {
        // As in DuckDB, all of them have to be there.
        let is_there = |name: &String| Expr::IsNotNull(Box::new(Expr::Identifier(Ident::with_quote('"', name.clone()))));
        select_of(&mut query).selection = values.iter().map(is_there).reduce(and);
    }
    query
}

fn renamed(mut call: Expr, name: &str) -> Expr {
    if let Expr::Function(function) = &mut call {
        function.name = vec![Ident::with_quote('"', name)].into();
    }
    call
}
