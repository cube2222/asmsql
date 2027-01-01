//! Functions that calculate something for each value of a list, such as `list_transform(a, lambda x: x + 1)` and `list_filter(a, lambda x: x > 1)`. A lambda can also use the
//! columns of the row, and have others in it.
//!
//! Before parsing, two other ways to write that become the same:
//!
//! ```text
//! list_transform(a, x -> x + 1)       list_transform(a, lambda x: x + 1)
//! [x + 1 for x in a if x > 1]         list_comprehension(a, lambda x: x + 1, lambda x: x > 1)
//! ```
//!
//! For other functions, `x -> y` is about JSON.

use super::{
    expression::{Results, Scope, exact, expression},
    list_functions::list,
    lists::{self, values_of},
    running_texts::call,
    star::Star,
    structs,
    subqueries::Around,
    types, unsupported,
    walk::walk,
    Columns,
};
use crate::{Each, Expr, ExprKind, Reduce, Result, Type};
use sqlparser::{
    ast::{self, Ident, LambdaFunction, LambdaFunctionParameter, LambdaSyntax, OneOrManyWithParens, Visitor},
    parser::{Parser, ParserError},
    tokenizer::{Token, TokenWithSpan},
};
use std::{cell::RefCell, collections::HashMap, ops::ControlFlow, sync::atomic::{AtomicUsize, Ordering::Relaxed}};

/// The function that a comprehension becomes. Nobody has to write that.
const COMPREHENSION: &str = "list_comprehension";

/// What's behind a name such as `list_transform`.
fn kind(name: &str) -> Option<&str> {
    let short = name.strip_prefix("list_").or_else(|| name.strip_prefix("array_")).unwrap_or(name);
    ["transform", "apply", "filter", "reduce", "comprehension"].contains(&short).then_some(short)
}

/// `None` if there's no function with this name here.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    if let Some((list, value, filter)) = without_lambda(name, arguments) {
        return Some(for_each(expr, list, value.as_ref(), filter.as_ref(), scope));
    }
    Some(match (kind(name)?, arguments) {
        ("transform" | "apply", [values, value]) => for_each(expr, values, Some(value), None, scope),
        ("reduce", [values, next, start @ ..]) if start.len() <= 1 => reduced(expr, values, next, start.first(), scope),
        ("filter", [values, filter]) => for_each(expr, values, None, Some(filter), scope),
        ("comprehension", [values, value, filter @ ..]) if filter.len() <= 1 => for_each(expr, values, Some(value), filter.first(), scope),
        _ => return None,
    })
}

/// Functions from PostgreSQL that are the same as one with a lambda: the list, and what [`for_each`] needs. Null is the same as null in all of them.
///
/// ```text
/// array_remove(a, v)        list_filter(a, lambda x: x IS DISTINCT FROM v)
/// array_replace(a, v, w)    list_transform(a, lambda x: if(x IS NOT DISTINCT FROM v, w, x))
/// array_positions(a, v)     [i for x, i in a if x IS NOT DISTINCT FROM v]
/// ```
fn without_lambda<'e>(name: &str, arguments: &'e [ast::Expr]) -> Option<(&'e ast::Expr, Option<ast::Expr>, Option<ast::Expr>)> {
    // Nobody has columns with these names by accident.
    let names = ["a value of the list", "its place"].map(|name| Ident::with_quote('"', name));
    let [item, place] = names.each_ref().map(|name| Box::new(ast::Expr::Identifier(name.clone())));
    let lambda = |body: ast::Expr| {
        let params = names.iter().map(|name| LambdaFunctionParameter { name: name.clone(), data_type: None }).collect();
        ast::Expr::Lambda(LambdaFunction { params: OneOrManyWithParens::Many(params), body: Box::new(body), syntax: LambdaSyntax::LambdaKeyword })
    };
    let is_same = |value: &ast::Expr| ast::Expr::IsNotDistinctFrom(item.clone(), Box::new(ast::Expr::Nested(Box::new(value.clone()))));
    Some(match (name, arguments) {
        ("array_remove", [list, value]) => (list, None, Some(lambda(ast::Expr::IsDistinctFrom(item.clone(), Box::new(ast::Expr::Nested(Box::new(value.clone()))))))),
        ("array_replace", [list, value, new]) => (list, Some(lambda(call(Ident::new("if"), vec![is_same(value), new.clone(), *item.clone()], None, None))), None),
        ("array_positions", [list, value]) => (list, Some(lambda(*place)), Some(lambda(is_same(value)))),
        _ => return None,
    })
}

/// The new list has `value` for each value of the old one for which `filter` is true.
fn for_each(expr: &ast::Expr, values: &ast::Expr, value: Option<&ast::Expr>, filter: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    /// Up to this many values, a list whose values are known one by one becomes a new one like that.
    const FEW: usize = 100;
    let list = list(expr, values, scope)?;
    let [value, filter] = [value, filter].map(|lambda| lambda.map(|lambda| Lambda::new(expr, lambda, 1)).transpose());
    let (value, filter) = (value?, filter?);
    let mut both = |item: Expr, place: Expr| -> Result<(Expr, Option<Expr>)> {
        let arguments = [item, place];
        let filter = filter.as_ref().map(|filter| condition(expr, filter.call(&arguments, scope)?)).transpose()?;
        let [item, _] = &arguments;
        let value = value.as_ref().map_or_else(|| Ok(item.clone()), |value| value.call(&arguments, scope))?;
        Ok((value, filter))
    };
    if let Some(items) = lists::known_values(&list, FEW) {
        let results = items.into_iter().zip(1..).map(|(item, place)| both(item, Expr::constant(place, Type::Int64))).collect::<Result<Vec<_>>>()?;
        let is_known = |filter: &Option<Expr>| filter.as_ref().is_none_or(|filter| matches!(filter.kind, ExprKind::Constant(_) | ExprKind::Null));
        if !results.is_empty() && results.iter().all(|(_, filter)| is_known(filter)) {
            let ty = results[0].0.ty;
            let left: Vec<Option<Expr>> = results.into_iter().filter(|(_, filter)| filter.as_ref().is_none_or(|filter| types::constant(filter) == Some(1))).map(|(value, _)| Some(value)).collect();
            return if left.is_empty() { Ok(lists::empty(ty)) } else { lists::make(types::alternatives(left)?) };
        }
    }
    let items = Items::of(list);
    let (value, filter) = both(items.value(), items.place())?;
    filter.iter().chain([&value]).try_for_each(|part| check(expr, part))?;
    Ok(items.each(value, filter))
}

/// What lambdas are about: the values of a list and their places. While it's not known yet what's calculated from them, columns that no table has stand for these. A list of
/// structs is [several lists](Type::stored_types), and only those are read that are needed.
pub struct Items {
    list: Expr,
    /// The column that stands for the first part of a value. The place comes after all parts.
    first: usize,
}

impl Items {
    pub fn of(list: Expr) -> Items {
        let first = own_columns(list.ty.stored_types().len() + 1);
        Items { list, first }
    }

    pub fn value(&self) -> Expr {
        let mut columns = self.first..;
        Expr::each_stored(values_of(self.list.ty).expect("it's a list"), &mut |ty| Expr::column(columns.next().expect("there are enough numbers"), ty))
    }

    pub fn place(&self) -> Expr {
        Expr::column(self.first + self.list.ty.stored_types().len(), Type::Int64)
    }

    /// The list with this value for each of its own ones, or for those that pass a filter.
    pub fn each(&self, value: Expr, filter: Option<Expr>) -> Expr {
        let ty = Type::list(value.ty);
        let part = |value: Expr| {
            let exprs = [value].into_iter().chain(filter.clone()).collect();
            let (list, others, exprs) = self.in_columns(exprs, None, vec![]);
            let mut exprs = exprs.into_iter();
            let value = exprs.next().expect("that's the first one");
            Expr::each_value(list, others, Each { filter: exprs.next(), value })
        };
        let mut parts = value.stored().into_iter().map(part);
        Expr::each_stored(ty, &mut |_| parts.next().expect("there's one for each part"))
    }

    /// What an expression about a value and its place is for the value at this place. It's null if the list has none there.
    pub fn at(&self, place: &Expr, expr: &Expr) -> Expr {
        let own: Vec<Expr> = lists::item(self.list.clone(), place.clone()).stored().into_iter().chain([place.clone()]).collect();
        let types: HashMap<usize, Type> = expr.columns().into_iter().map(|column| (column.column_number(), column.ty)).collect();
        expr.with_columns(&|number| number.checked_sub(self.first).and_then(|number| own.get(number).cloned()).unwrap_or_else(|| Expr::column(number, types[&number])))
    }

    /// The list itself.
    pub fn list(&self) -> &Expr {
        &self.list
    }

    /// The list with the values of an expression, if that's just a value of the list, or a field of it.
    pub fn list_of(&self, expr: &Expr) -> Option<Expr> {
        let ExprKind::Column(number) = expr.kind else { return None };
        self.list.clone().stored().into_iter().nth(number.checked_sub(self.first)?)
    }

    /// Whether an expression depends on a value or its place.
    pub fn are_in(&self, expr: &Expr) -> bool {
        expr.column_numbers().range(self.first..=self.first + self.list.ty.stored_types().len()).next().is_some()
    }

    /// The same expressions as in [`Reduce`], given the column that stands for the result so far, or as in [`Each`] without one. Also returns the list that has the values, and the
    /// others, of which some are known already. If several fields of a struct are needed, the lists of all but one of them are among the others.
    fn in_columns(&self, exprs: Vec<Expr>, result: Option<usize>, mut others: Vec<Expr>) -> (Expr, Vec<Expr>, Vec<Expr>) {
        let (value, place, first_other) = if result.is_some() { (Reduce::VALUE, Reduce::PLACE, Reduce::OTHERS) } else { (Each::VALUE, Each::PLACE, Each::OTHERS) };
        let lists = self.list.clone().stored();
        let own = own_columns(first_other);
        let is_needed = |list: &usize| exprs.iter().any(|expr| !expr.find(|part| part.kind == ExprKind::Column(self.first + list)).is_empty());
        let mut needed = (0..lists.len()).filter(is_needed);
        let main = needed.next().unwrap_or(0);
        let more: Vec<usize> = needed.collect();
        let first = own + first_other + others.len();
        others.extend(more.iter().map(|list| lists[*list].clone()));
        let of_place = || Expr::column(own + place, Type::Int64);
        let renumbered = |part: &Expr| match part.kind {
            ExprKind::Column(number) if result == Some(number) => Some(Expr::column(own + Reduce::RESULT, part.ty)),
            ExprKind::Column(number) if number == self.first + main => Some(Expr::column(own + value, part.ty)),
            ExprKind::Column(number) if number == self.first + lists.len() => Some(of_place()),
            ExprKind::Column(number) => {
                let list = more.iter().position(|list| self.first + list == number)?;
                Some(lists::item(Expr::column(first + list, lists[more[list]].ty), of_place()))
            }
            _ => None,
        };
        let (known, rest) = (first_other + others.len(), RefCell::new(vec![]));
        let exprs = exprs.iter().map(|expr| inside(&expr.replaced(&renumbered), own, known, &rest)).collect();
        others.extend(rest.into_inner());
        (lists[main].clone(), others, exprs)
    }
}

/// A filter that isn't a boolean can still be cast to one, as in DuckDB.
fn condition(expr: &ast::Expr, condition: Expr) -> Result<Expr> {
    let condition = condition.without_small();
    match condition.ty {
        Type::Boolean => Ok(condition),
        _ if types::is_null(&condition) => Ok(Expr::null(Type::Boolean)),
        ty if types::is_number(ty) => types::cast(condition, Type::Boolean),
        ty => unsupported(format!("`{expr}`, because {ty} isn't a condition")),
    }
}

/// So many columns that aren't those of any table. While a lambda is looked at, they stand for its arguments.
fn own_columns(count: usize) -> usize {
    static USED: AtomicUsize = AtomicUsize::new(1 << 40);
    USED.fetch_add(count, Relaxed)
}

/// `list_reduce(a, lambda r, x: r + x, 0)`
fn reduced(expr: &ast::Expr, values: &ast::Expr, next: &ast::Expr, start: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    let mut list = list(expr, values, scope)?.without_small();
    let next = Lambda::new(expr, next, 2)?;
    let start = start.map(|start| expression(start, scope)).transpose()?;
    let mut ty = match &start {
        Some(start) if !types::is_null(start) => start.ty,
        _ => values_of(list.ty).expect("it's a list"),
    };
    // The result of a step has the type that the next one gets, so both have to be the same in the end.
    let result = own_columns(1);
    let (items, next) = loop {
        if ty.is_composite() {
            return unsupported(format!("`{expr}`, because its result has the type {ty}"));
        }
        if start.is_none() && values_of(list.ty) != Some(ty) {
            list = lists::cast(list, ty, false)?;
        }
        let items = Items::of(list.clone());
        let next = next.call(&[Expr::column(result, ty), items.value(), items.place()], scope)?.without_small();
        let common = if types::is_null(&next) { ty } else { types::common(ty, next.ty)? };
        if common == ty {
            break (items, types::cast(next, ty)?);
        }
        ty = common;
    };
    check(expr, &next)?;
    let start = start.map(|start| types::cast(start, ty)).transpose()?;
    let start_number = start.is_some().then_some(0);
    let (list, others, mut next) = items.in_columns(vec![next], Some(result), start.into_iter().collect());
    Ok(Expr::reduced(list, others, Reduce { start: start_number, next: next.remove(0) }))
}

/// The same expression as in [`Each`] or [`Reduce`], given how many arguments there are before the others. Whatever doesn't need the value or its place is only calculated once for each row, and goes to `others`. That's not possible if it can fail,
/// because then a row without any values would fail as well.
fn inside(expr: &Expr, own: usize, arguments: usize, others: &RefCell<Vec<Expr>>) -> Expr {
    expr.replaced(&|part| {
        if let ExprKind::Column(number) = part.kind && (own..own + arguments).contains(&number) {
            return Some(Expr::column(number - own, part.ty));
        }
        let columns = part.column_numbers();
        // Nobody would notice one in here that isn't known yet.
        let is_unknown = part.kind == ExprKind::Unknown;
        let is_other = is_unknown || !columns.is_empty() && columns.range(own..own + arguments).next().is_none() && (matches!(part.kind, ExprKind::Column(_)) || !part.is_fallible());
        is_other.then(|| {
            let mut others = others.borrow_mut();
            others.push(part.clone());
            Expr::column(arguments + others.len() - 1, part.ty)
        })
    })
}

/// The planner would have to know about these.
fn check(expr: &ast::Expr, part: &Expr) -> Result<()> {
    let is_large = |part: &Expr| part.ty.is_large() || matches!(part.kind, ExprKind::LargeConstant(_));
    if part.find(is_large).is_empty() { Ok(()) } else { unsupported(format!("`{expr}`, because its lambda is about decimals that need more than 64 bits")) }
}

/// A lambda in a query.
struct Lambda<'e> {
    names: Vec<&'e Ident>,
    body: &'e ast::Expr,
}

impl<'e> Lambda<'e> {
    /// `least` is how many names it needs. One more can stand for the place.
    fn new(expr: &ast::Expr, lambda: &'e ast::Expr, least: usize) -> Result<Self> {
        let ast::Expr::Lambda(LambdaFunction { params, body, .. }) = lambda else { return unsupported(format!("`{expr}`, because `{lambda}` isn't a lambda, such as `lambda x: x + 1`")) };
        let names: Vec<&Ident> = params.iter().map(|LambdaFunctionParameter { name, .. }| name).collect();
        if !(least..=least + 1).contains(&names.len()) {
            let arguments = if least == 1 { "a value" } else { "the result so far and the next value" };
            return unsupported(format!("`{expr}`, because its lambda gets {arguments}, and maybe the place"));
        }
        if walk(&**body, &mut Subqueries).is_break() {
            return unsupported(format!("`{expr}`, because there's a subquery in its lambda"));
        }
        Ok(Lambda { names, body })
    }

    /// What it calculates from these arguments.
    fn call(&self, arguments: &[Expr], scope: &mut dyn Scope) -> Result<Expr> {
        exact(self.body, &mut LambdaScope { outer: scope, names: &self.names, arguments })
    }
}

struct Subqueries;

impl Visitor for Subqueries {
    type Break = ();

    fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
        ControlFlow::Break(())
    }
}

/// Within a lambda, its names come before all others.
struct LambdaScope<'s, 'a> {
    outer: &'s mut dyn Scope<'a>,
    names: &'s [&'s Ident],
    arguments: &'s [Expr],
}

impl LambdaScope<'_, '_> {
    fn argument(&self, name: &Ident) -> Option<&Expr> {
        let is_same = |own: &&Ident| own.value.eq_ignore_ascii_case(&name.value);
        self.names.iter().position(is_same).map(|number| &self.arguments[number])
    }
}

impl<'a> Scope<'a> for LambdaScope<'_, 'a> {
    fn around(&self) -> Around<'a> {
        self.outer.around()
    }

    fn has(&self, name: &ast::Expr) -> bool {
        let first = match name {
            ast::Expr::Identifier(name) => Some(name),
            ast::Expr::CompoundIdentifier(names) => names.first(),
            _ => None,
        };
        first.is_some_and(|name| self.argument(name).is_some()) || self.outer.has(name)
    }

    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        struct Finder<'f>(&'f dyn Fn(&Ident) -> bool);
        impl Visitor for Finder<'_> {
            type Break = ();

            fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
                match expr {
                    ast::Expr::Identifier(name) if self.0(name) => ControlFlow::Break(()),
                    ast::Expr::CompoundIdentifier(names) if self.0(&names[0]) => ControlFlow::Break(()),
                    _ => ControlFlow::Continue(()),
                }
            }
        }
        if let ast::Expr::Identifier(name) = expr && let Some(argument) = self.argument(name) {
            return Ok(Some(argument.clone()));
        }
        if let ast::Expr::CompoundIdentifier(names) = expr && let Some(argument) = self.argument(&names[0]) {
            // If there's JSON on the way, somebody asks for a part of the names.
            let (value, count) = structs::fields_after(argument.clone(), &names[1..])?;
            if count == names.len() - 1 {
                return Ok(Some(value));
            }
            if let Some(of) = structs::fields_of(value.ty) {
                return structs::no_field(expr, &names[count + 1].value, of);
            }
        }
        // Outside of the lambda, names have the meaning that they have there, also those of other items of the same `SELECT`.
        if let ast::Expr::Identifier(_) = expr {
            return exact(expr, &mut *self.outer).map(Some);
        }
        // Nobody else knows these names.
        if walk(expr, &mut Finder(&|name| self.argument(name).is_some())).is_break() { Ok(None) } else { self.outer.column(expr) }
    }

    fn all(&self, star: &Star) -> Result<Columns> {
        self.outer.all(star)
    }

    fn row(&self, name: &Ident) -> Option<Columns> {
        if self.argument(name).is_some() { None } else { self.outer.row(name) }
    }

    fn results(&mut self) -> Option<&mut Results<'a>> {
        self.outer.results()
    }

    fn rows(&mut self) -> Result<Vec<Expr>> {
        // The last argument is always the place of the value.
        Ok(self.outer.rows()?.into_iter().chain(self.arguments.last().cloned()).collect())
    }

    fn outer_row(&mut self) -> Result<Option<Expr>> {
        self.outer.outer_row()
    }
}

// ---- Parsing ----

fn is_word(token: &Token, word: &str) -> bool {
    matches!(token, Token::Word(other) if other.quote_style.is_none() && other.value.eq_ignore_ascii_case(word))
}

/// `lambda x: x + 1` or `lambda x, i: x + i`, if that's what comes next.
pub fn parse(parser: &mut Parser) -> Option<std::result::Result<ast::Expr, ParserError>> {
    let next = |number: usize| &parser.peek_nth_token_ref(number).token;
    if !is_word(next(0), "lambda") || !matches!(next(1), Token::Word(_)) || !matches!(next(2), Token::Colon | Token::Comma) {
        return None;
    }
    let mut lambda = || {
        parser.next_token();
        let params = parser.parse_comma_separated(|parser| Ok(LambdaFunctionParameter { name: parser.parse_identifier()?, data_type: None }))?;
        parser.expect_token(&Token::Colon)?;
        let body = Box::new(parser.parse_expr()?);
        Ok(ast::Expr::Lambda(LambdaFunction { params: OneOrManyWithParens::Many(params), body, syntax: LambdaSyntax::LambdaKeyword }))
    };
    Some(lambda())
}

/// What's within the same brackets.
#[derive(Default)]
struct Within {
    tokens: Vec<TokenWithSpan>,
    /// Whether it's the arguments of a function that takes lambdas, and where the last one starts, if it isn't the first. That's the list.
    takes_lambdas: bool,
    argument: Option<usize>,
    /// Where the words `for`, `in` and `if` are.
    words: Vec<(usize, &'static str)>,
}

/// Writes all lambdas in the same way.
pub fn with_lambdas(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    // Nearly no query has any.
    if !tokens.iter().any(|token| token.token == Token::Arrow || is_word(&token.token, "for")) {
        return tokens;
    }
    let mut around: Vec<Within> = vec![];
    let mut here = Within::default();
    for token in tokens {
        match &token.token {
            Token::LParen | Token::LBracket => {
                let last = here.tokens.iter().rev().find(|token| !matches!(token.token, Token::Whitespace(_)));
                let takes_lambdas = token.token == Token::LParen && matches!(last, Some(TokenWithSpan { token: Token::Word(word), .. }) if kind(&word.value.to_lowercase()).is_some());
                around.push(std::mem::replace(&mut here, Within { takes_lambdas, ..Within::default() }));
                around.last_mut().expect("it was just added").tokens.push(token);
            }
            Token::RParen | Token::RBracket if !around.is_empty() => {
                let inside = std::mem::replace(&mut here, around.pop().expect("there's one"));
                let comprehension = if token.token == Token::RBracket { comprehension(&inside, &token) } else { None };
                match comprehension {
                    Some(tokens) => {
                        here.tokens.pop();
                        here.tokens.extend(tokens);
                    }
                    None => {
                        here.tokens.extend(inside.tokens);
                        here.tokens.push(token);
                    }
                }
            }
            Token::Arrow if let Some(names) = here.argument.and_then(|start| names(&here.tokens[start..])) => {
                here.tokens.truncate(here.argument.take().expect("it was there"));
                here.tokens.extend(lambda(&names, &token));
            }
            _ => {
                if token.token == Token::Comma && here.takes_lambdas {
                    here.argument = Some(here.tokens.len() + 1);
                }
                if let Some(word) = ["for", "in", "if"].into_iter().find(|word| is_word(&token.token, word)) {
                    here.words.push((here.tokens.len(), word));
                }
                here.tokens.push(token);
            }
        }
    }
    // If brackets are missing, the parser says so.
    for outer in around.into_iter().rev() {
        let inside = std::mem::replace(&mut here, outer);
        here.tokens.extend(inside.tokens);
    }
    here.tokens
}

/// The names at the start of `x -> ...` or `(x, i) -> ...`, if that's all there is before the arrow.
fn names(tokens: &[TokenWithSpan]) -> Option<Vec<Token>> {
    let mut tokens: Vec<&Token> = tokens.iter().map(|token| &token.token).filter(|token| !matches!(token, Token::Whitespace(_))).collect();
    if let [Token::LParen, .., Token::RParen] = tokens[..] {
        tokens = tokens[1..tokens.len() - 1].to_vec();
    } else if tokens.len() != 1 {
        return None;
    }
    let is_right = |(number, token): (usize, &&Token)| if number.is_multiple_of(2) { matches!(token, Token::Word(_)) } else { **token == Token::Comma };
    (!tokens.is_empty() && tokens.len() % 2 == 1 && tokens.iter().enumerate().all(is_right)).then(|| tokens.into_iter().step_by(2).cloned().collect())
}

/// `lambda x, i:`
fn lambda(names: &[Token], place: &TokenWithSpan) -> Vec<TokenWithSpan> {
    let space = || Token::Whitespace(sqlparser::tokenizer::Whitespace::Space);
    let mut tokens = vec![Token::make_word("lambda", None), space()];
    names.iter().enumerate().for_each(|(number, name)| {
        tokens.extend((number > 0).then_some(Token::Comma));
        tokens.push(name.clone());
    });
    tokens.extend([Token::Colon, space()]);
    tokens.into_iter().map(|token| TokenWithSpan::new(token, place.span)).collect()
}

/// `x + 1 for x in a if x > 1`, as a call of a function. `None` if it's something else.
fn comprehension(Within { tokens, words, .. }: &Within, place: &TokenWithSpan) -> Option<Vec<TokenWithSpan>> {
    let (start, _) = *words.iter().find(|(_, word)| *word == "for")?;
    let (list, _) = *words.iter().find(|(at, word)| *word == "in" && *at > start)?;
    let names = names(&tokens[start + 1..list]).or_else(|| names_without_brackets(&tokens[start + 1..list]))?;
    // Right after `in`, it's the function.
    let is_empty = |tokens: &[TokenWithSpan]| tokens.iter().all(|token| matches!(token.token, Token::Whitespace(_)));
    let filter = words.iter().find(|(at, word)| *word == "if" && *at > list && !is_empty(&tokens[list + 1..*at])).map(|(at, _)| *at);
    let new = |token: Token| TokenWithSpan::new(token, place.span);
    let in_brackets = |tokens: &[TokenWithSpan]| [&[new(Token::LParen)], tokens, &[new(Token::RParen)]].concat();
    let mut call = vec![new(Token::make_word(COMPREHENSION, None)), new(Token::LParen)];
    call.extend(in_brackets(&tokens[list + 1..filter.unwrap_or(tokens.len())]));
    for body in [Some(&tokens[..start]), filter.map(|filter| &tokens[filter + 1..])].into_iter().flatten() {
        call.push(new(Token::Comma));
        call.extend(lambda(&names, place));
        call.extend(in_brackets(body));
    }
    call.push(new(Token::RParen));
    Some(call)
}

fn names_without_brackets(tokens: &[TokenWithSpan]) -> Option<Vec<Token>> {
    let place = tokens.first()?.clone();
    let bracket = |token: Token| TokenWithSpan::new(token, place.span);
    names(&[&[bracket(Token::LParen)], tokens, &[bracket(Token::RParen)]].concat())
}

#[cfg(test)]
mod tests {
    use super::super::statement::tokenized;

    #[test]
    fn other_ways_to_write_them() {
        for (sql, expected) in [
            ("list_transform(a, x -> x + 1)", "list_transform(a, lambda x: x + 1)"),
            ("list_filter(n->'a', (x, i) -> x -> 'b' > i)", "list_filter(n->'a', lambda x,i: x -> 'b' > i)"),
            ("f(x -> 'a')", "f(x -> 'a')"),
            ("[x for x in a]", "list_comprehension(( a),lambda x: (x ))"),
            ("[x + i for x, i in b[1:2] if x > substring(s for 2)]", "list_comprehension(( b[1:2] ),lambda x,i: (x + i ),lambda x,i: ( x > substring(s for 2)))"),
            ("[[y for y in x] for x in if(b, a, c)]", "list_comprehension(( if(b, a, c)),lambda x: (list_comprehension(( x),lambda y: (y )) ))"),
            ("a[1] || [1, 2]", "a[1] || [1, 2]"),
            ("list_apply(a, x -> list_apply(x, y -> y * 2))", "list_apply(a, lambda x: list_apply(x, lambda y: y * 2))"),
        ] {
            let tokens = super::with_lambdas(tokenized(sql).unwrap());
            let without_spaces = |sql: &str| sql.replace(' ', "");
            assert_eq!(without_spaces(&tokens.iter().map(|token| token.token.to_string()).collect::<String>()), without_spaces(expected), "{sql}");
        }
    }
}
