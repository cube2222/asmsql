//! Words that the parser keeps for itself, although PostgreSQL and DuckDB allow them as names of tables and columns: `SELECT sort, start FROM t open`. They get quotes, so that the parser
//! takes them for what they are.

use super::{file_names, statement::ends_value};
use sqlparser::{keywords::Keyword, tokenizer::{Token, TokenWithSpan, Word}};

/// Each of them, with the words before and after it that make it something else. A bracket after it always does, and so does the start of a statement.
const WORDS: [(Keyword, &[Keyword], &[Keyword]); 16] = [
    (Keyword::CLUSTER, &[], &[]),
    (Keyword::CONNECT, &[], &[]),
    (Keyword::DISTRIBUTE, &[], &[]),
    (Keyword::EXPLAIN, &[], &[]),
    (Keyword::GLOBAL, &[], &[]),
    (Keyword::MATCH, &[], &[]),
    (Keyword::MINUS, &[], &[Keyword::SELECT, Keyword::ALL, Keyword::DISTINCT, Keyword::WITH, Keyword::VALUES, Keyword::TABLE]),
    (Keyword::OPEN, &[], &[]),
    (Keyword::OPERATOR, &[], &[]),
    (Keyword::PARTITION, &[], &[Keyword::BY]),
    (Keyword::PREWHERE, &[], &[]),
    (Keyword::SAMPLE, &[Keyword::USING], &[]),
    (Keyword::SETTINGS, &[], &[]),
    (Keyword::SORT, &[], &[]),
    (Keyword::START, &[], &[]),
    (Keyword::VALUES, &[], &[]),
];

/// The same for `VIEW`, which only is one in a statement of its own.
const BEFORE_VIEW: [Keyword; 6] = [Keyword::CREATE, Keyword::REPLACE, Keyword::TEMP, Keyword::TEMPORARY, Keyword::DROP, Keyword::RECURSIVE];

/// What can come before a value that's just a column.
const BEFORE_VALUE: [Keyword; 13] = [
    Keyword::SELECT, Keyword::DISTINCT, Keyword::ALL, Keyword::BY, Keyword::WHERE, Keyword::HAVING, Keyword::ON, Keyword::AND, Keyword::OR, Keyword::NOT, Keyword::WHEN, Keyword::THEN, Keyword::ELSE,
];

/// And what after it.
const AFTER_VALUE: [Keyword; 19] = [
    Keyword::FROM, Keyword::AS, Keyword::IS, Keyword::IN, Keyword::AND, Keyword::OR, Keyword::NOT, Keyword::BETWEEN, Keyword::ORDER, Keyword::GROUP, Keyword::HAVING, Keyword::LIMIT, Keyword::ASC, Keyword::DESC,
    Keyword::NULLS, Keyword::THEN, Keyword::ELSE, Keyword::END, Keyword::UNION,
];

/// What can also be the name of a file, as in `FROM order.csv`.
const BEFORE_ENDING: [Keyword; 20] = [
    Keyword::ALL, Keyword::CREATE, Keyword::DISTINCT, Keyword::FROM, Keyword::GROUP, Keyword::HAVING, Keyword::JOIN, Keyword::LATERAL, Keyword::LIMIT, Keyword::OFFSET, Keyword::ORDER, Keyword::PIVOT, Keyword::SELECT,
    Keyword::TABLE, Keyword::TO, Keyword::UNION, Keyword::UNPIVOT, Keyword::WHERE, Keyword::WINDOW, Keyword::WITH,
];

/// The words before the brackets of a type, such as `MAP(VARCHAR, INTERVAL)`.
const TYPES: [&str; 4] = ["map", "struct", "row", "union"];

fn word(token: Option<&Token>) -> Option<&Word> {
    if let Some(Token::Word(word)) = token && word.quote_style.is_none() { Some(word) } else { None }
}

fn is_one_of(token: Option<&Token>, words: &[Keyword]) -> bool {
    word(token).is_some_and(|word| words.contains(&word.keyword))
}

/// Whether `INTERVAL` is a column, and not the start of a constant or a type.
fn is_column(before: Option<&Token>, after: Option<&Token>, is_in_type: bool) -> bool {
    let is_operator = |token: &Token| matches!(token, Token::Comma | Token::Period | Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq | Token::Mul | Token::Div | Token::StringConcat);
    let starts = is_one_of(before, &BEFORE_VALUE) || before.is_some_and(|token| is_operator(token) || matches!(token, Token::LParen | Token::Plus | Token::Minus));
    // A sign could also belong to a number, as in `INTERVAL -5 DAY`.
    let ends = is_one_of(after, &AFTER_VALUE) || after.is_none_or(|token| is_operator(token) || matches!(token, Token::RParen | Token::SemiColon | Token::DoubleColon));
    starts && ends && !is_in_type
}

/// Gives quotes to all that are names.
pub fn with_quotes(mut tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let is_space = |token: &TokenWithSpan| matches!(token.token, Token::Whitespace(_));
    // Whether each bracket around the current token belongs to a type, and where the last token is.
    let (mut brackets, mut last): (Vec<bool>, Option<usize>) = (vec![], None);
    for at in 0..tokens.len() {
        if is_space(&tokens[at]) {
            continue;
        }
        let previous = last.map(|last: usize| &tokens[last].token);
        let after = tokens[at + 1..].iter().find(|token| !is_space(token)).map(|token| &token.token);
        let is_start = previous.is_none_or(|previous| *previous == Token::SemiColon);
        let is_name = match &tokens[at].token {
            Token::Word(word) if word.quote_style.is_none() && BEFORE_ENDING.contains(&word.keyword) && file_names::is_ending(&tokens[at + 1..]) => true,
            Token::LParen => {
                brackets.push(word(previous).is_some_and(|word| TYPES.iter().any(|ty| word.value.eq_ignore_ascii_case(ty))));
                false
            }
            Token::RParen => {
                brackets.pop();
                false
            }
            Token::Word(word) if word.quote_style.is_none() && !is_start => match word.keyword {
                // The parser only expects `SELECT TOP 10`.
                Keyword::TOP => !(is_one_of(previous, &[Keyword::SELECT, Keyword::DISTINCT, Keyword::ALL]) && matches!(after, Some(Token::Number(..) | Token::LParen))),
                _ if after == Some(&Token::LParen) => false,
                Keyword::VIEW => !is_one_of(previous, &BEFORE_VIEW),
                Keyword::INTERVAL => is_column(previous, after, brackets.last() == Some(&true)),
                // `* EXCLUDE (a)` is something else, and so is `EXCLUDE TIES` in a window.
                Keyword::EXCLUDE => previous == Some(&Token::Comma),
                // Only a name right after a value could be meant for it.
                Keyword::SET => previous.is_some_and(|previous| ends_value(previous) || *previous == Token::Comma),
                keyword => WORDS.iter().any(|(word, before, next)| *word == keyword && !is_one_of(previous, before) && !is_one_of(after, next)),
            },
            _ => false,
        };
        if is_name && let Token::Word(word) = &mut tokens[at].token {
            (word.quote_style, word.keyword) = (Some('"'), Keyword::NoKeyword);
        }
        last = Some(at);
    }
    tokens
}
