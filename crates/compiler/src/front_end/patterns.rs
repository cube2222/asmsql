//! Other ways to compare a text with patterns than a single `LIKE` or a regular expression:
//!
//! ```text
//! s LIKE ANY ('a%', '%b')            s LIKE 'a%' OR s LIKE '%b'
//! s NOT LIKE ALL ('a%', '%b')        s NOT LIKE 'a%' AND s NOT LIKE '%b'
//! s LIKE ANY (patterns)              the same for the values of a list
//! s GLOB '*.cs[vV]'                  s ~ '\.cs[vV]$'
//! ```
//!
//! For constants, separate patterns are faster than one regular expression for all of them. With 10 words in `l_comment`, that took 232 ms of CPU time instead of 359, of which 75 are for
//! reading the column.

use super::{
    expression::{Scope, constant_text, expression, like, not},
    lists,
    statement::parsed_expr,
    types,
    unsupported,
    walk::walk_mut,
};
use crate::{Expr, Regex, Result, TextFunction, Type};
use sqlparser::{
    ast::{self, FunctionArg, FunctionArgExpr, FunctionArguments, VisitorMut},
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::Token,
};
use std::ops::ControlFlow;

// ---- `ANY` and `ALL` ----

/// What comes after `LIKE`.
struct Patterns<'a> {
    of: Vec<&'a ast::Expr>,
    /// Whether a text has to match all of them.
    all: bool,
}

impl<'a> Patterns<'a> {
    /// `None` if it's a single pattern. The parser only knows `ANY`, and thinks that the others are functions.
    fn new(pattern: &'a ast::Expr, has_any: bool) -> Option<Self> {
        let (of, all): (Vec<&ast::Expr>, bool) = match pattern {
            ast::Expr::Tuple(of) if has_any => (of.iter().collect(), false),
            ast::Expr::Nested(of) if has_any => (vec![of], false),
            of if has_any => (vec![of], false),
            ast::Expr::Function(function) if let FunctionArguments::List(list) = &function.args => {
                let all = match &function.name.to_string().to_lowercase()[..] {
                    "all" => true,
                    "some" => false,
                    _ => return None,
                };
                let argument = |argument: &'a FunctionArg| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = argument { Some(expr) } else { None };
                (list.args.iter().map(argument).collect::<Option<_>>()?, all)
            }
            _ => return None,
        };
        let of = if let [ast::Expr::Array(ast::Array { elem, .. })] = &of[..] { elem.iter().collect() } else { of };
        Some(Patterns { of, all })
    }
}

/// `value LIKE ANY (...)` and so on. `None` if there's only a single pattern.
pub fn any_like(expr: &ast::Expr, scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let (negated, any, value, pattern, escape, ignores_case) = match expr {
        ast::Expr::Like { negated, any, expr, pattern, escape_char } => (*negated, *any, expr, pattern, escape_char, false),
        ast::Expr::ILike { negated, any, expr, pattern, escape_char } => (*negated, *any, expr, pattern, escape_char, true),
        _ => return None,
    };
    let patterns = Patterns::new(pattern, any)?;
    let mut with = |pattern: &ast::Expr| {
        let matches = like(expr, value, pattern, escape.as_deref(), ignores_case, scope)?;
        Ok(if negated { not(matches) } else { matches })
    };
    if let [single] = patterns.of[..]
        && constant_text(single).is_none()
    {
        if let ast::Expr::Subquery(_) = single {
            return Some(unsupported(format!("`{expr}`, because the patterns are from a subquery. `EXISTS (SELECT 1 FROM ... WHERE text LIKE pattern)` works")));
        }
        return Some(match expression(single, scope) {
            Ok(list) if lists::values_of(list.ty).is_some() => of_list(expr, single, patterns.all).and_then(|expr| expression(&expr, scope)),
            Ok(_) => like(expr, value, single, escape.as_deref(), ignores_case, scope).map(|matches| if negated { not(matches) } else { matches }),
            Err(error) => Err(error),
        });
    }
    let matches: Result<Vec<Expr>> = patterns.of.iter().map(|pattern| with(pattern)).collect();
    Some(matches.and_then(|matches| {
        let both = |left: Expr, right: Expr| if patterns.all { types::and(left, right) } else { left.or_if_needed(right) };
        matches.into_iter().reduce(both).map_or_else(|| Ok(Expr::constant(patterns.all as i64, Type::Boolean)), Ok)
    }))
}

/// The same for the values of a list, as a function of it.
fn of_list(expr: &ast::Expr, list: &ast::Expr, all: bool) -> Result<ast::Expr> {
    let mut each = expr.clone();
    let (ast::Expr::Like { any, pattern, .. } | ast::Expr::ILike { any, pattern, .. }) = &mut each else { unreachable!("it's one of these") };
    (*any, **pattern) = (false, parsed_expr("\"a pattern\""));
    // If nothing decides about it, but there are nulls, nobody knows.
    let template = if all {
        "CASE WHEN len(list_filter(patterns, lambda \"a pattern\": NOT (each))) > 0 THEN false WHEN len(list_filter(patterns, lambda \"a pattern\": (each) IS NULL)) > 0 THEN NULL WHEN patterns IS NOT NULL THEN true END"
    } else {
        "CASE WHEN len(list_filter(patterns, lambda \"a pattern\": (each))) > 0 THEN true WHEN len(list_filter(patterns, lambda \"a pattern\": (each) IS NULL)) > 0 THEN NULL WHEN patterns IS NOT NULL THEN false END"
    };
    struct Put<'a> {
        list: &'a ast::Expr,
        each: &'a ast::Expr,
    }
    impl VisitorMut for Put<'_> {
        type Break = ();

        fn post_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
            if let ast::Expr::Identifier(name) = expr
                && name.quote_style.is_none()
            {
                match &name.value[..] {
                    "patterns" => *expr = self.list.clone(),
                    "each" => *expr = self.each.clone(),
                    _ => {}
                }
            }
            ControlFlow::Continue(())
        }
    }
    let mut result = parsed_expr(template);
    _ = walk_mut(&mut result, &mut Put { list, each: &each });
    Ok(result)
}

// ---- `GLOB` ----

/// Whether the next words are `GLOB` or `NOT GLOB`, and which one it is. As a name, something else comes after it.
fn next_glob(parser: &Parser) -> Option<bool> {
    let word = |at: usize, name: &str| matches!(parser.peek_nth_token_ref(at).token, Token::Word(ref word) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(name));
    let negated = word(0, "not");
    let at = negated as usize;
    let has_pattern = match &parser.peek_nth_token_ref(at + 1).token {
        Token::SingleQuotedString(_) | Token::LParen => true,
        Token::Word(word) => matches!(word.keyword, Keyword::NoKeyword | Keyword::NULL),
        _ => false,
    };
    (word(at, "glob") && has_pattern).then_some(negated)
}

pub fn is_glob_next(parser: &Parser) -> bool {
    next_glob(parser).is_some()
}

/// `s GLOB '*.csv'` as a function.
pub fn parse_glob(parser: &mut Parser, left: &ast::Expr, precedence: u8) -> Option<std::result::Result<ast::Expr, ParserError>> {
    let negated = next_glob(parser)?;
    (0..1 + negated as usize).for_each(|_| _ = parser.next_token());
    Some(parser.parse_subexpr(precedence).map(|pattern| {
        let mut call = parsed_expr("glob(1, 2)");
        let ast::Expr::Function(ast::Function { args: FunctionArguments::List(list), .. }) = &mut call else { unreachable!("it's a function") };
        list.args = [left.clone(), pattern].map(|argument| FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))).into();
        if negated { ast::Expr::UnaryOp { op: ast::UnaryOperator::Not, expr: Box::new(call) } } else { call }
    }))
}

/// Whether a text looks like a file name with `*`, `?` and `[a-z]`, as in DuckDB: `[!a]` is any character but `a`, and a backslash comes before those that aren't special.
pub fn glob(expr: &ast::Expr, value: Expr, pattern: &str) -> Result<Expr> {
    // As for `LIKE`, and as a regular expression.
    let (mut like, mut regex) = (Some(String::new()), String::new());
    let mut chars = pattern.chars().peekable();
    let push = |char: char, like: &mut Option<String>, regex: &mut String| {
        if let Some(like) = like {
            like.extend(['%', '_', '\\'].contains(&char).then_some('\\'));
            like.push(char);
        }
        regex.push_str(&escaped(char));
    };
    while let Some(char) = chars.next() {
        match char {
            '*' => {
                like.iter_mut().for_each(|like| like.push('%'));
                regex.push_str("(?s:.*)");
            }
            '?' => {
                like.iter_mut().for_each(|like| like.push('_'));
                regex.push_str("(?s:.)");
            }
            '\\' => match chars.next() {
                Some(char) => push(char, &mut like, &mut regex),
                // Nothing ends like that.
                None => return Ok(Expr::case(value.is_null(), Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean))),
            },
            '[' => {
                like = None;
                let negated = chars.next_if_eq(&'!').is_some();
                let (mut set, mut is_closed) = (String::new(), false);
                let mut is_first = true;
                while let Some(char) = chars.next() {
                    if char == ']' && !is_first {
                        is_closed = true;
                        break;
                    }
                    is_first = false;
                    set += &escaped(char);
                    if chars.peek() == Some(&'-') && chars.clone().nth(1).is_some_and(|end| end != ']') {
                        chars.next();
                        set = format!("{set}-{}", escaped(chars.next().expect("something comes after it")));
                    }
                }
                if !is_closed {
                    return unsupported(format!("`{expr}`, because a `[` in the pattern has no `]`"));
                }
                regex += &format!("[{}{set}]", if negated { "^" } else { "" });
            }
            char => push(char, &mut like, &mut regex),
        }
    }
    if let Some(like) = like {
        return Ok(Expr::like(value, Expr::text(like.as_bytes()), Some('\\'), false));
    }
    // Looking for something anywhere is faster than going through everything before it.
    let start = regex.strip_prefix("(?s:.*)").map_or(format!("^{regex}"), str::to_string);
    let regex = start.strip_suffix("(?s:.*)").map_or(format!("{start}$"), str::to_string);
    match Regex::matches(&regex, "") {
        Ok(regex) => Ok(Expr::of_text(TextFunction::Regex(regex.into()), value)),
        Err(reason) => unsupported(format!("`{expr}`: {reason}")),
    }
}

fn escaped(char: char) -> String {
    if char.is_ascii_punctuation() { format!("\\{char}") } else { char.to_string() }
}
