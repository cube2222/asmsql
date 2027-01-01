//! Parses SQL, and finds out what's in there before anything is known about the tables.

use super::{Clauses, array_of, arrays, as_of, attached, depth::{self, Balance, DEEPEST, DEEPEST_FOR_PARSER}, file_names, file_options::{self, Formats}, json, json_table, kept_order, lambda, names, other_names, outside, patterns, pivots, positional, random, rows_in_select, samples, script::{Command, Names, ScriptOptions, commands}, star, structs, subqueries::{Carried, Change, Context, id}, summary, ties, unnest, unsupported, walk::{walk, walk_mut}, windows};
use crate::{Error, Known, Program, Result, Schema, SubqueryId, Zone};
use sqlparser::{
    ast::{self, LimitClause, ObjectNamePart, SetExpr, SetOperator, SetQuantifier, Visitor, VisitorMut},
    dialect::{Dialect, DuckDbDialect, Precedence},
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Location, Token, TokenWithSpan, Tokenizer, Whitespace},
};
use std::{any::TypeId, cell::{Cell, RefCell}, collections::{BTreeMap, HashMap, HashSet}, ops::ControlFlow, time::{SystemTime, UNIX_EPOCH}};

/// A statement in SQL. Whenever more is known about its subqueries, it can be turned into a program again.
#[derive(Clone)]
pub struct Statement {
    /// Some of it can change once the tables are known, see [`Change`].
    query: RefCell<Box<ast::Query>>,
    has_columns: Cell<bool>,
    tables: Vec<String>,
    /// When it started, as a [`Type::Timestamp`](crate::Type::Timestamp) in UTC. That's what `now()` returns everywhere in it.
    now: i64,
    /// What its random numbers are made from.
    seed: i64,
    /// The time zone that timestamps with one are shown in.
    zone: Zone,
    levels: usize,
    has_filters: bool,
}

impl Statement {
    /// For a script that is a single query.
    pub fn new(sql: &str, zone: Zone, formats: Formats) -> Result<Statement> {
        let mut commands: Vec<_> = commands(sql, &Names::default(), ScriptOptions { zone, formats, functions: &[], is_session: false })?.into_iter().map(|entry| entry.command).filter(Command::returns_rows).collect();
        match (commands.pop(), &commands[..]) {
            (Some(Command::Query(statement)), []) => Ok(statement),
            _ => unsupported("anything but a single query here"),
        }
    }

    /// `seed` is the one of the statement before, or anything for the first one.
    pub(super) fn of(mut query: Box<ast::Query>, zone: Zone, formats: Formats, seed: i64, has_filters: bool) -> Result<Statement> {
        _ = walk_mut(&mut query, &mut Balance);
        let levels = depth::depth(&query)?;
        json::without_jsonb(&query)?;
        let mut only_selects = OnlySelects::default();
        file_options::as_tables(&mut query, formats)?;
        attached::number_queries(&mut query);
        other_names::replace(&mut query, false);
        samples::samples_as_subqueries(&mut query, &mut || only_selects.new_place())?;
        change_each(&mut query, &mut |query| {
            ties::as_condition(query, &mut || only_selects.new_place())?;
            positional::as_full_joins(query, &mut || only_selects.new_place())
        })?;
        let seed = random::next_seed(seed, random::number_calls(&mut query));
        other_names::replace(&mut query, true);
        _ = walk_mut(&mut query, &mut only_selects);
        windows::without_names(&mut query)?;
        random::number_rows(&mut query, &mut || only_selects.new_place());
        let tables = TableNames::of(&query);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("it's after 1970").as_micros() as i64;
        Ok(Statement { has_columns: Cell::new(star::is_in(&query)), query: RefCell::new(query), tables, now, seed, zone, levels, has_filters })
    }

    /// Whoever turns it into a program and runs that needs a stack that's large enough for this, see [`with_levels`](depth::with_levels).
    pub fn levels(&self) -> usize {
        self.levels
    }

    pub(super) fn seed(&self) -> i64 {
        self.seed
    }

    /// The names of all tables, each of them once.
    pub fn tables(&self) -> &[String] {
        &self.tables
    }

    /// Whether the first rows that it finds are probably enough, because it has a limit and no order. It only looks at the outermost query.
    pub fn may_end_early(&self) -> bool {
        let query = self.query.borrow();
        let has_limit = query.fetch.is_some() || matches!(&query.limit_clause, Some(LimitClause::LimitOffset { limit: Some(_), .. } | LimitClause::OffsetCommaLimit { .. }));
        let is_grouped = |select: &ast::Select| !matches!(&select.group_by, ast::GroupByExpr::Expressions(keys, _) if keys.is_empty());
        has_limit && query.order_by.is_none() && matches!(&*query.body, ast::SetExpr::Select(select) if !is_grouped(select))
    }

    /// Whether there may be filters anywhere in it.
    pub fn has_filters(&self) -> bool {
        self.has_filters
    }

    /// Whether any of these names is in it, for example that of a column.
    pub fn mentions(&self, names: &[&str]) -> bool {
        struct Find<'a>(&'a [&'a str]);
        impl Visitor for Find<'_> {
            type Break = ();

            fn pre_visit_ident(&mut self, name: &ast::Ident) -> ControlFlow<()> {
                if self.0.iter().any(|other| name.value.eq_ignore_ascii_case(other)) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            }
        }
        walk(&*self.query.borrow(), &mut Find(names)).is_break()
    }

    /// Whether there's a `*` or `COLUMNS` in it, which stand for all columns.
    pub fn uses_all_columns(&self) -> bool {
        struct Find;
        impl Visitor for Find {
            type Break = ();

            fn pre_visit_select(&mut self, select: &ast::Select) -> ControlFlow<()> {
                let is_star = |item: &ast::SelectItem| matches!(item, ast::SelectItem::Wildcard(_) | ast::SelectItem::QualifiedWildcard(..));
                if select.projection.iter().any(is_star) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            }
        }
        self.has_columns.get() || walk(&*self.query.borrow(), &mut Find).is_break()
    }

    /// Whether it only uses columns with these names. Then it doesn't matter if there are others. That's not certain if it uses a name of something else, such as that of a result.
    pub fn only_uses(&self, columns: &[String]) -> bool {
        struct Find<'a>(&'a [String]);
        impl Visitor for Find<'_> {
            type Break = ();

            fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
                let is_known = |name: &ast::Ident| self.0.iter().any(|column| column.eq_ignore_ascii_case(&name.value));
                let is_other = match expr {
                    ast::Expr::Identifier(name) => !is_known(name),
                    ast::Expr::CompoundIdentifier(names) => !names.iter().any(is_known),
                    _ => false,
                };
                if is_other { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            }
        }
        !self.uses_all_columns() && walk(&*self.query.borrow(), &mut Find(columns)).is_continue()
    }

    /// Everything that has to run. The schemas are in the order of the tables.
    pub fn program(&self, schemas: &[Schema], known: &Known) -> Result<Program> {
        loop {
            let context = Context::new(&self.tables, schemas, known, (self.now, self.zone), self.seed, self.has_columns.get());
            let root = Clauses::new(&self.query.borrow(), &[]).and_then(|clauses| clauses.resolve(&context, None, &Carried::default()));
            if let Some(change) = context.change() {
                let mut query = self.query.borrow_mut();
                match change {
                    Change::Waits(program) => {
                        program.queries.iter().try_for_each(|query| structs::check_plan(&query.plan))?;
                        return Ok(program);
                    }
                    Change::Outside(at) => outside::mark(&mut query, at),
                    Change::Expanded(expanded) => {
                        expanded.put_into(&mut query);
                        self.has_columns.set(star::is_in(&query));
                    }
                }
                continue;
            }
            let root = context.add(root?);
            let has_intervals = context.has_intervals.get();
            let (queries, first) = context.into_queries();
            queries[root].result().into_iter().try_for_each(|(_, ty)| structs::check(ty))?;
            queries.iter().try_for_each(|query| structs::check_plan(&query.plan))?;
            return Ok(Program { queries, root, first, has_intervals });
        }
    }
}

/// SQL as in DuckDB, with a few exceptions. Everything else that a query could need is the same as in [`DuckDbDialect`].
#[derive(Debug)]
pub(super) struct QueryDialect;

impl QueryDialect {
    /// The priority of all operators for bits.
    fn of_bits(&self) -> u8 {
        self.prec_value(Precedence::PlusMinus) - 1
    }
}

macro_rules! as_in_duckdb {
    ($($name:ident)*) => {$(
        fn $name(&self) -> bool {
            DuckDbDialect.$name()
        }
    )*};
}

impl Dialect for QueryDialect {
    /// Parts of the parser ask for the type.
    fn dialect(&self) -> TypeId {
        TypeId::of::<DuckDbDialect>()
    }

    /// `->`, `->>`, `#>` and `#>>` come before all other operators, also before `::`. So `n->>'x' = 'a'` compares the field, and `n->'x'::INTEGER` casts
    /// it. In DuckDB, they come last, and in PostgreSQL somewhere in the middle, where both would cast the key.
    ///
    /// `^` is a power, and not an operation on bits. So it comes before `*`, but after a sign, for which the parser uses the same number as for `*`. As in
    /// PostgreSQL and DuckDB, `||` comes after `+`, so `'a' || 1 + 2` is `a3`. In between are the operators for bits, which are all equal. `~` and its relatives are the
    /// same as `LIKE`, unless there's nothing before them.
    fn get_next_precedence(&self, parser: &Parser) -> Option<std::result::Result<u8, ParserError>> {
        let of_sign = self.prec_value(Precedence::MulDivModOp);
        if patterns::is_glob_next(parser) {
            return Some(Ok(self.prec_value(Precedence::Like)));
        }
        // As in PostgreSQL, where all operators of extensions are like `||`.
        if arrays::next_operator(parser).is_some() {
            return Some(Ok(self.of_bits() - 1));
        }
        match parser.peek_token_ref().token {
            Token::Arrow | Token::LongArrow | Token::HashArrow | Token::HashLongArrow => Some(Ok(self.prec_value(Precedence::DoubleColon) + 1)),
            Token::Caret => Some(Ok(of_sign)),
            Token::Mul | Token::Div | Token::DuckIntDiv | Token::Mod => Some(Ok(of_sign - 1)),
            Token::Ampersand | Token::Pipe | Token::Sharp | Token::ShiftLeft | Token::ShiftRight => Some(Ok(self.of_bits())),
            // The others from PostgreSQL about JSON, such as `@>`, are next to `||`.
            Token::StringConcat | Token::CaretAt | Token::HashMinus | Token::AtQuestion | Token::AtAt | Token::AtArrow | Token::ArrowAt | Token::Overlap | Token::Question | Token::QuestionPipe | Token::QuestionAnd => Some(Ok(self.of_bits() - 1)),
            // It's only between a key and a value, as in `json_object('a': 1)`.
            Token::Colon => Some(Ok(self.prec_unknown())),
            Token::Tilde | Token::TildeAsterisk | Token::ExclamationMarkTilde | Token::ExclamationMarkTildeAsterisk
            | Token::DoubleTilde | Token::DoubleTildeAsterisk | Token::ExclamationMarkDoubleTilde | Token::ExclamationMarkDoubleTildeAsterisk => Some(Ok(self.prec_value(Precedence::Like))),
            _ => None,
        }
    }

    /// Lambdas, whose arrows would be about JSON. For the bits of a number, `~` comes after `+`, so `~1 + 1` is -3, as in PostgreSQL and DuckDB.
    fn parse_prefix(&self, parser: &mut Parser) -> Option<std::result::Result<ast::Expr, ParserError>> {
        if let Some(lambda) = lambda::parse(parser) {
            return Some(lambda);
        }
        let is_flipped = parser.consume_token(&Token::Tilde);
        is_flipped.then(|| Ok(ast::Expr::UnaryOp { op: ast::UnaryOperator::BitwiseNot, expr: Box::new(parser.parse_subexpr(self.of_bits())?) }))
    }

    /// The parser only knows `#`, `^@` and `&&` in PostgreSQL, and `GLOB` nowhere.
    fn parse_infix(&self, parser: &mut Parser, left: &ast::Expr, precedence: u8) -> Option<std::result::Result<ast::Expr, ParserError>> {
        if let Some(glob) = patterns::parse_glob(parser, left, precedence) {
            return Some(glob);
        }
        if let Some((op, tokens)) = arrays::next_operator(parser) {
            (0..tokens).for_each(|_| parser.advance_token());
            return Some(parser.parse_subexpr(precedence).map(|right| ast::Expr::BinaryOp { left: Box::new(left.clone()), op, right: Box::new(right) }));
        }
        let operators = [(Token::Sharp, ast::BinaryOperator::PGBitwiseXor), (Token::CaretAt, ast::BinaryOperator::PGStartsWith), (Token::Overlap, ast::BinaryOperator::PGOverlap)];
        let (_, op) = operators.into_iter().find(|(token, _)| parser.consume_token(token))?;
        Some(parser.parse_subexpr(precedence).map(|right| ast::Expr::BinaryOp { left: Box::new(left.clone()), op, right: Box::new(right) }))
    }

    /// As in PostgreSQL and DuckDB, `LIKE` comes before `=`, so `s LIKE 'a%' = true` is about whether it matches.
    fn prec_value(&self, precedence: Precedence) -> u8 {
        match precedence {
            Precedence::Like => DuckDbDialect.prec_value(Precedence::Eq) + 1,
            _ => DuckDbDialect.prec_value(precedence),
        }
    }

    /// `LIMIT 5, 10`
    fn supports_limit_comma(&self) -> bool {
        true
    }

    /// Otherwise, `count(a = 1)` is a function with an argument that's called `a`. DuckDB itself doesn't have that either.
    fn supports_named_fn_args_with_eq_operator(&self) -> bool {
        false
    }

    /// As in `json_object('a': 1)`, and `json_object('a' VALUE 1)`.
    fn supports_named_fn_args_with_expr_name(&self) -> bool {
        true
    }

    fn supports_named_fn_args_with_colon_operator(&self) -> bool {
        true
    }

    /// Otherwise, `n->'x'` is one. See [`lambda`].
    fn supports_lambda_functions(&self) -> bool {
        false
    }

    /// As in `lag(x IGNORE NULLS)`. DuckDB only has that, and the parser only knows the one after the brackets there.
    fn supports_window_function_null_treatment_arg(&self) -> bool {
        true
    }

    /// As in PostgreSQL. In DuckDB, `0x1F` is 0 with the name `x1F`.
    fn supports_non_decimal_integer_literals(&self) -> bool {
        true
    }

    /// As in `E'a\nb'`.
    fn supports_string_escape_constant(&self) -> bool {
        true
    }

    fn supports_select_wildcard_except(&self) -> bool {
        true
    }

    /// Also for `* LIKE`, see [`star::with_marked_patterns`].
    fn supports_select_wildcard_ilike(&self) -> bool {
        true
    }

    fn supports_select_wildcard_rename(&self) -> bool {
        true
    }

    fn is_identifier_start(&self, char: char) -> bool {
        DuckDbDialect.is_identifier_start(char)
    }

    fn is_identifier_part(&self, char: char) -> bool {
        DuckDbDialect.is_identifier_part(char)
    }

    fn identifier_quote_style(&self, name: &str) -> Option<char> {
        DuckDbDialect.identifier_quote_style(name)
    }

    fn supports_string_literal_column_alias(&self, explicit: bool) -> bool {
        DuckDbDialect.supports_string_literal_column_alias(explicit)
    }

    fn supports_string_literal_table_alias(&self, explicit: bool) -> bool {
        DuckDbDialect.supports_string_literal_table_alias(explicit)
    }

    /// `MAP(VARCHAR, INTEGER)`
    fn supports_map_typedef_with_parentheses(&self) -> bool {
        true
    }

    as_in_duckdb! {
        allow_extract_single_quotes support_map_literal_syntax supports_aggregate_order_by_with_empty_args supports_array_typedef_with_brackets
        supports_bitwise_shift_operators supports_comma_separated_trim supports_comparison_in_between_low_bound supports_cte_materialization
        supports_dictionary_syntax supports_filter_during_aggregation supports_from_first_select supports_group_by_expr
        supports_named_fn_args_with_assignment_operator supports_nested_comments supports_notnull_operator supports_numeric_literal_underscores
        supports_order_by_all supports_select_wildcard_exclude supports_select_wildcard_replace supports_tilde_like_match_operator
        supports_trailing_commas
    }
}

/// Whether it can be the end of a value, so that something like `ISNULL` can come after it, and not another value.
pub(super) fn ends_value(token: &Token) -> bool {
    match token {
        Token::Word(word) => word.quote_style.is_some() || word.keyword == Keyword::NoKeyword || matches!(word.keyword, Keyword::NULL | Keyword::END | Keyword::TRUE | Keyword::FALSE),
        token => matches!(token, Token::RParen | Token::RBracket | Token::Number(..) | Token::SingleQuotedString(_)),
    }
}

/// All tokens of a script. Each of them has another place, also in different statements.
pub(super) fn tokenized(sql: &str) -> Result<Vec<TokenWithSpan>> {
    let mut tokens = Tokenizer::new(&QueryDialect, sql).tokenize_with_location().map_err(ParserError::from)?;
    // Only the tokenizer has to know that a text can be written like that.
    for token in &mut tokens {
        token.token = match std::mem::replace(&mut token.token, Token::EOF) {
            Token::EscapedStringLiteral(text) | Token::NationalStringLiteral(text) | Token::DollarQuotedString(ast::DollarQuotedString { value: text, .. }) => Token::SingleQuotedString(text),
            token => token,
        };
    }
    // The parser doesn't know these types in front of a string, but it knows other names for them.
    const NAMES: [(&str, &str); 3] = [("timestamp_ns", "TIMESTAMP"), ("timestamptz_ns", "TIMESTAMPTZ"), ("time_ns", "TIME")];
    let other_name = |token: &Token| match token {
        Token::Word(word) if word.quote_style.is_none() => NAMES.iter().find(|(name, _)| word.value.eq_ignore_ascii_case(name)).map(|(_, other)| *other),
        _ => None,
    };
    let (mut result, mut skipped): (Vec<TokenWithSpan>, _) = (vec![], None);
    for (i, token) in tokens.iter().enumerate() {
        let last = result.iter().rposition(|token| !matches!(token.token, Token::Whitespace(_)));
        let next = tokens[i + 1..].iter().find(|token| !matches!(token.token, Token::Whitespace(_)));
        if let Some(name) = other_name(&token.token) && next.is_some_and(|next| matches!(next.token, Token::SingleQuotedString(_))) {
            let words = [Token::make_keyword(name), Token::LParen, Token::Number("9".into(), false), Token::RParen];
            result.extend(words.map(|word| TokenWithSpan::new(word, token.span)));
        } else if let Token::SingleQuotedString(more) = &token.token
            && let Some(last) = last
            && result[last..].iter().any(|token| matches!(token.token, Token::Whitespace(Whitespace::Newline | Whitespace::SingleLineComment { .. })))
            && let Token::SingleQuotedString(text) = &mut result[last].token
        {
            // In standard SQL, a text goes on in the next line.
            text.push_str(more);
        } else if let Token::Word(word) = &token.token
            && word.quote_style.is_none()
            && word.value.eq_ignore_ascii_case("isnull")
            && last.is_some_and(|last| ends_value(&result[last].token))
            && next.is_none_or(|next| next.token != Token::LParen)
        {
            result.extend(["IS", "NULL"].map(|word| TokenWithSpan::new(Token::make_keyword(word), token.span)));
        } else if let Token::Placeholder(text) = &token.token && text == "?" {
            // In PostgreSQL, that's an operator for JSON, and so are `?|` and `?&`.
            let (operator, len) = match tokens.get(i + 1).map(|next| &next.token) {
                Some(Token::Pipe) => (Token::QuestionPipe, 2),
                Some(Token::Ampersand) => (Token::QuestionAnd, 2),
                _ => (Token::Question, 1),
            };
            skipped = (len > 1).then_some(i + 1);
            result.push(TokenWithSpan::new(operator, token.span));
        } else if skipped == Some(i) {
        } else if let Token::Number(digits, false) = &token.token {
            result.push(TokenWithSpan::new(Token::Number(in_decimal(digits), false), token.span));
        } else {
            result.push(token.clone());
        }
    }
    Ok(names::with_quotes(result))
}

/// Parses a query.
pub(super) fn with_syntax(tokens: Vec<TokenWithSpan>) -> Result<Box<ast::Query>> {
    with_attached(tokens, &HashSet::new(), &[])
}

/// The same if something was attached with these names, and there are these functions for its queries.
pub(super) fn with_attached(tokens: Vec<TokenWithSpan>, attached: &HashSet<String>, functions: &[&str]) -> Result<Box<ast::Query>> {
    // The parser only knows `TABLE t` within a query.
    let is_table = tokens.iter().find(|token| !matches!(token.token, Token::Whitespace(_))).is_some_and(|token| matches!(&token.token, Token::Word(word) if word.keyword == Keyword::TABLE));
    let tokens = if is_table { [&[TokenWithSpan::wrap(Token::LParen)][..], &tokens, &[TokenWithSpan::wrap(Token::RParen)]].concat() } else { tokens };
    let tokens = as_of::with_marks(star::with_marked_patterns(windows::with_marked_exclusions(with_brackets_around_keys(with_select_first(pivots::with_marked_parts(lambda::with_lambdas(samples::with_simple_samples(samples::with_samples_of_tables(summary::with_calls(positional::with_marks(tokens)))?))))))))?;
    let (nodes, brackets) = (depth::most_nodes(&tokens), depth::most_brackets(&tokens));
    // Within some expressions, the parser then tries something else, and has another error in the end.
    let is_too_deep = |error: &ParserError| *error == ParserError::RecursionLimitExceeded || brackets > DEEPEST;
    let mut statements = depth::while_parsing(nodes, || parser(tokens).parse_statements()).map_err(|error| if is_too_deep(&error) { Error::TooDeep } else { error.into() })?;
    let (Some(ast::Statement::Query(mut query)), None) = (statements.pop(), statements.pop()) else { return unsupported("anything but a query here") };
    attached::join_names(&mut query, attached, functions)?;
    file_names::join_parts(&mut query);
    Ok(query)
}

/// A number such as `1_000` or `0x1F` as others are written.
fn in_decimal(number: &str) -> String {
    let digits = number.replace('_', "");
    let radix = match digits.get(..2).map(str::to_lowercase).as_deref() {
        Some("0x") => 16,
        Some("0o") => 8,
        Some("0b") => 2,
        _ => return digits,
    };
    // If it's too large, it stays as it is for the error.
    u128::from_str_radix(&digits[2..], radix).map_or(digits, |number| number.to_string())
}

/// Puts `SELECT` first everywhere: `FROM t SELECT x WHERE y > 5` becomes `SELECT x FROM t WHERE y > 5`, and `FROM t WHERE y > 5` becomes `SELECT * FROM t WHERE y > 5`.
/// The parser only knows some of that.
fn with_select_first(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    /// What's within the same brackets.
    #[derive(Default)]
    struct Here {
        /// Whether a query can start with the next word.
        starts: bool,
        /// Whether one starts after something like `WITH a AS (...)`.
        starts_later: bool,
        /// If it starts with `FROM`, where that is, and the `SELECT` after it, as long as what's in there goes on.
        from: Option<(usize, Option<usize>)>,
    }
    let new = || Here { starts: true, ..Here::default() };
    let mut order: Vec<usize> = (0..tokens.len()).collect();
    let mut without_select = vec![];
    // What's within a part that moves was moved before that, and still has the same places.
    let mut finish = |here: &mut Here, end: usize| match here.from.take() {
        Some((from, Some(select))) => order[from..end].rotate_left(select - from),
        Some((from, None)) => without_select.push(from),
        None => {}
    };
    let (mut around, mut here, mut last) = (vec![], new(), (Token::EOF, Keyword::NoKeyword));
    for (number, TokenWithSpan { token, .. }) in tokens.iter().enumerate() {
        let word = match token {
            Token::Whitespace(_) => continue,
            Token::Word(word) => word.keyword,
            _ => Keyword::NoKeyword,
        };
        let starts = std::mem::take(&mut here.starts);
        match (token, word) {
            // `trim(FROM x)` is something else.
            (Token::LParen, _) => around.push(std::mem::replace(&mut here, Here { starts: last.1 != Keyword::TRIM, ..Here::default() })),
            (Token::RParen, _) => {
                finish(&mut here, number);
                here = around.pop().unwrap_or_default();
            }
            // These are about the columns of a `*`.
            (_, Keyword::EXCEPT) if last.0 == Token::Mul => {}
            (Token::SemiColon, _) | (_, Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT) => {
                finish(&mut here, number);
                here = new();
            }
            // `UNION ALL BY NAME`
            (_, Keyword::ALL | Keyword::DISTINCT | Keyword::BY | Keyword::NAME) if starts => here.starts = true,
            (_, Keyword::WITH) if starts => here.starts_later = true,
            (_, Keyword::FROM) if starts || here.starts_later => (here.from, here.starts_later) = (Some((number, None)), false),
            (_, Keyword::SELECT) => {
                here.starts_later = false;
                here.from = here.from.map(|(from, _)| (from, Some(number)));
            }
            (_, Keyword::WHERE | Keyword::GROUP | Keyword::HAVING | Keyword::QUALIFY | Keyword::WINDOW | Keyword::ORDER | Keyword::LIMIT | Keyword::OFFSET | Keyword::FETCH) => finish(&mut here, number),
            _ => {}
        }
        last = (token.clone(), word);
    }
    for mut here in [here].into_iter().chain(around) {
        finish(&mut here, tokens.len());
    }
    if without_select.is_empty() && order.is_sorted() {
        return tokens;
    }
    let mut result = Vec::with_capacity(tokens.len() + 2 * without_select.len());
    for number in order {
        let token = tokens[number].clone();
        if without_select.contains(&number) {
            result.extend([Token::make_keyword("SELECT"), Token::Mul].map(|new| TokenWithSpan::new(new, token.span)));
        }
        result.push(token);
    }
    result
}

fn parser(tokens: Vec<TokenWithSpan>) -> Parser<'static> {
    Parser::new(&QueryDialect).with_recursion_limit(DEEPEST_FOR_PARSER).with_tokens_with_locations(tokens)
}

/// For the parser, a bracket at the start of a key in `ROLLUP`, `CUBE` and `GROUPING SETS` always has several keys in it, also the first one of
/// `ROLLUP ((a + b) * 2)`. So this puts brackets around such keys.
fn with_brackets_around_keys(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    // Where the bracket at a position ends, for those that open one.
    let mut ends: HashMap<usize, usize> = HashMap::new();
    let mut open = vec![];
    for (i, TokenWithSpan { token, .. }) in tokens.iter().enumerate() {
        match token {
            Token::LParen => open.push(i),
            Token::RParen => ends.extend(open.pop().map(|start| (start, i))),
            _ => {}
        }
    }
    let is_space = |i: &usize| matches!(tokens[*i].token, Token::Whitespace(_));
    let after = |i: usize| (i + 1..tokens.len()).find(|i| !is_space(i)).unwrap_or(tokens.len());
    let is_word = |i: usize, words: &[&str]| matches!(tokens.get(i).map(|token| &token.token), Some(Token::Word(word)) if words.iter().any(|other| word.value.eq_ignore_ascii_case(other)));
    let mut added: BTreeMap<usize, Token> = BTreeMap::new();
    for word in (0..tokens.len()).filter(|i| is_word(*i, &["rollup", "cube", "sets"])) {
        let mut before = after(word);
        let Some(&end) = ends.get(&before) else { continue };
        while before < end {
            let start = after(before);
            let mut next = start;
            while next < end && tokens[next].token != Token::Comma {
                next = after(ends.get(&next).copied().unwrap_or(next));
            }
            let is_list = |last: &usize| after(*last) == next && !is_word(after(start), &["select", "with"]);
            if ends.get(&start).is_some_and(|last| !is_list(last)) {
                added.insert(start, Token::LParen);
                added.insert(next, Token::RParen);
            }
            before = next;
        }
    }
    let bracket = |(i, token): (usize, &TokenWithSpan)| added.get(&i).map(|bracket| TokenWithSpan::new(bracket.clone(), token.span));
    tokens.iter().enumerate().flat_map(|token| bracket(token).into_iter().chain([token.1.clone()])).collect()
}

/// Turns everything that isn't a `SELECT` into one. So `VALUES (1), (2) LIMIT 1` becomes `SELECT * FROM (VALUES (1), (2)) LIMIT 1`, and
/// `a UNION b ORDER BY x` becomes `SELECT * FROM (a UNION b) ORDER BY x`. The end of a query also gets simpler, see [`only_limit`].
#[derive(Default)]
struct OnlySelects {
    /// The addresses of the subqueries in `FROM`. If they are only a list of values, or `UNION` and so on, they stay as they are. Each is only there until its turn comes, because after
    /// that, another query can get the same one.
    in_from: Vec<usize>,
    /// The same for other places where that's possible for `UNION`, but not for values.
    others: Vec<usize>,
    /// How many were added.
    added: u64,
}

/// Changes a query and everything in it that's a query, starting from the outside.
fn change_each(query: &mut ast::Query, change: &mut dyn FnMut(&mut ast::Query) -> Result<()>) -> Result<()> {
    struct Each<'a> {
        change: &'a mut dyn FnMut(&mut ast::Query) -> Result<()>,
        result: Result<()>,
    }
    impl VisitorMut for Each<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
            self.result = (self.change)(query);
            if self.result.is_err() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    let mut each = Each { change, result: Ok(()) };
    _ = walk_mut(query, &mut each);
    each.result
}

/// A query that is known to be valid.
pub(super) fn parsed(sql: &str) -> Box<ast::Query> {
    tokenized(sql).and_then(with_syntax).expect("it's valid")
}

/// The same for an expression.
pub(super) fn parsed_expr(sql: &str) -> ast::Expr {
    let SetExpr::Select(mut select) = *parsed(&format!("SELECT {sql}")).body else { unreachable!("it's a `SELECT`") };
    let Some(ast::SelectItem::UnnamedExpr(expr)) = select.projection.pop() else { unreachable!("it has one item") };
    expr
}

fn address(query: &ast::Query) -> usize {
    std::ptr::from_ref(query).addr()
}

/// Whether something goes on with a side without brackets, as in `a UNION b UNION c`. Then all of them are sides of the same operation, which
/// makes a difference for types.
fn is_same_union(operation: (SetOperator, SetQuantifier), side: &SetExpr) -> bool {
    let is_simple = operation.0 == SetOperator::Union && !matches!(operation.1, SetQuantifier::ByName | SetQuantifier::AllByName | SetQuantifier::DistinctByName);
    is_simple && matches!(side, SetExpr::SetOperation { op, set_quantifier, .. } if (*op, *set_quantifier) == operation)
}

/// Turns `OFFSET 5 ROWS FETCH FIRST 10 ROWS ONLY` into `LIMIT 10 OFFSET 5`. Without a number, it's one row. Other kinds of `FETCH` stay. The same goes for `SELECT TOP 10` from
/// SQL Server, and `LIMIT 5, 10` from MySQL.
fn only_limit(query: &mut ast::Query) {
    if let Some(LimitClause::OffsetCommaLimit { offset, limit }) = &query.limit_clause {
        let offset = ast::Offset { value: offset.clone(), rows: ast::OffsetRows::None };
        query.limit_clause = Some(LimitClause::LimitOffset { limit: Some(limit.clone()), offset: Some(offset), limit_by: vec![] });
    }
    if let SetExpr::Select(select) = &mut *query.body && query.limit_clause.is_none() && query.fetch.is_none() {
        let top = select.top.take_if(|top| !top.with_ties && !top.percent && top.quantity.is_some());
        let limit = top.and_then(|top| top.quantity).map(|quantity| match quantity {
            ast::TopQuantity::Expr(rows) => rows,
            ast::TopQuantity::Constant(rows) => ast::Expr::value(ast::Value::Number(rows.to_string(), false)),
        });
        query.limit_clause = limit.map(|limit| LimitClause::LimitOffset { limit: Some(limit), offset: None, limit_by: vec![] });
    }
    if let Some(LimitClause::LimitOffset { offset: Some(offset), .. }) = &mut query.limit_clause {
        offset.rows = ast::OffsetRows::None;
    }
    let is_limited = matches!(&query.limit_clause, Some(clause) if !matches!(clause, LimitClause::LimitOffset { limit: None, .. }));
    let Some(fetch) = query.fetch.take_if(|fetch| !fetch.with_ties && !fetch.percent && !is_limited) else { return };
    let rows = fetch.quantity.unwrap_or_else(|| ast::Expr::value(ast::Value::Number("1".into(), false)));
    let offset = if let Some(LimitClause::LimitOffset { offset, .. }) = query.limit_clause.take() { offset } else { None };
    query.limit_clause = Some(LimitClause::LimitOffset { limit: Some(rows), offset, limit_by: vec![] });
}

impl OnlySelects {
    fn change_joins(&mut self, table: &mut ast::TableWithJoins) {
        for join in &mut table.joins {
            let place = self.new_place();
            unnest::with_condition_inside(join, place);
        }
    }

    /// One that nothing else has, because lines start at 1.
    fn new_place(&mut self) -> Location {
        self.added += 1;
        Location { line: 0, column: self.added }
    }

    /// Turns a number of rows such as `(SELECT count(*) FROM t) / 2` into `(SELECT (SELECT count(*) FROM t) / 2)`, whose value is known before anything else.
    fn calculate_first(&mut self, rows: &mut ast::Expr) {
        struct Find;
        impl Visitor for Find {
            type Break = ();

            fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
                ControlFlow::Break(())
            }
        }
        if matches!(rows, ast::Expr::Subquery(_)) || walk(rows, &mut Find).is_continue() {
            return;
        }
        let mut query = parsed("SELECT 1");
        let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
        select.select_token.0.span.start = self.new_place();
        select.projection = vec![ast::SelectItem::UnnamedExpr(rows.clone())];
        *rows = ast::Expr::Subquery(query);
    }

    /// Turns a side of `UNION` and so on into a query, unless it's one already.
    fn make_query(&mut self, side: &mut Box<SetExpr>) {
        if !matches!(**side, SetExpr::Query(_)) {
            let mut query = parsed("SELECT 1");
            std::mem::swap(&mut query.body, side);
            **side = SetExpr::Query(query);
        }
        let SetExpr::Query(query) = &**side else { unreachable!("it was turned into one") };
        self.others.push(address(query));
    }
}

impl VisitorMut for OnlySelects {
    type Break = ();

    fn pre_visit_table_factor(&mut self, table: &mut ast::TableFactor) -> ControlFlow<()> {
        if let ast::TableFactor::NestedJoin { table_with_joins, .. } = table {
            self.change_joins(table_with_joins);
        }
        json_table::as_subquery(table);
        pivots::as_subquery(table, &mut || self.new_place());
        unnest::in_one_form(table);
        if let ast::TableFactor::Derived { subquery, .. } = table {
            self.in_from.push(address(subquery));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut ast::Select) -> ControlFlow<()> {
        array_of::keep_names(select);
        select.from.iter_mut().for_each(|table| self.change_joins(table));
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
        rows_in_select::as_unnest(query);
        kept_order::give_to_aggregates(query);
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
        // That's the same as nothing.
        if let ast::Expr::Function(ast::Function { args: ast::FunctionArguments::List(list), .. }) = expr && list.duplicate_treatment == Some(ast::DuplicateTreatment::All) {
            list.duplicate_treatment = None;
        }
        array_of::as_aggregate(expr, &mut || self.new_place());
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
        while let SetExpr::Query(inner) = &*query.body
            && query.to_string() == format!("({inner})")
        {
            *query = (**inner).clone();
        }
        if let SetExpr::Table(table) = &mut *query.body && let ast::Table { table_name: Some(name), schema_name: None } = &mut **table {
            // `TABLE t`
            let mut all = parsed("SELECT * FROM t");
            let SetExpr::Select(select) = &mut *all.body else { unreachable!("it's a `SELECT`") };
            select.select_token.0.span.start = self.new_place();
            let ast::TableFactor::Table { name: new, .. } = &mut select.from[0].relation else { unreachable!("it's a table") };
            *new = vec![name.clone()].into();
            query.body = all.body;
        }
        only_limit(query);
        if let Some(LimitClause::LimitOffset { limit, offset, .. }) = &mut query.limit_clause {
            limit.iter_mut().chain(offset.iter_mut().map(|offset| &mut offset.value)).for_each(|rows| self.calculate_first(rows));
        }
        // We decide ourselves whether it's better to store these.
        query.with.iter_mut().flat_map(|with| &mut with.cte_tables).for_each(|named| named.materialized = None);
        self.others.extend(query.with.iter().flat_map(|with| &with.cte_tables).map(|named| address(&named.query)));
        let [is_in_from, is_other] = [&mut self.in_from, &mut self.others].map(|all| {
            let count = all.len();
            all.retain(|other| *other != address(query));
            all.len() < count
        });
        let stays = match &*query.body {
            SetExpr::Values(_) => is_in_from && query.body.to_string() == query.to_string(),
            SetExpr::SetOperation { .. } => (is_in_from || is_other) && query.body.to_string() == query.to_string(),
            body => !matches!(body, SetExpr::Query(_)),
        };
        if !stays {
            let mut all = parsed("SELECT * FROM (SELECT 1)");
            std::mem::swap(&mut all.body, &mut query.body);
            let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
            select.select_token.0.span.start = self.new_place();
            let ast::TableFactor::Derived { subquery, .. } = &mut select.from[0].relation else { unreachable!("it's a subquery") };
            *subquery = all;
        }
        let mut next = &mut query.body;
        while let SetExpr::SetOperation { op, set_quantifier, left, right } = &mut **next {
            self.make_query(right);
            if is_same_union((*op, *set_quantifier), left) {
                next = left;
            } else {
                self.make_query(left);
                break;
            }
        }
        ControlFlow::Continue(())
    }
}

/// Finds the tables that a query reads, also in its subqueries. What's in `WITH` only counts if something uses it.
#[derive(Default)]
pub(super) struct TableNames {
    /// What's used by each subquery in `WITH`, and by the whole query, including the subqueries in it that have no name.
    used: HashMap<SubqueryId, Vec<Used>>,
    /// Those around the current place.
    around: Vec<SubqueryId>,
    /// The names that each of the queries around the current place can use, with their subqueries.
    named: Vec<Vec<(String, SubqueryId)>>,
    /// The same for the subqueries in `WITH`, which can only use those before them.
    in_with: HashMap<SubqueryId, Vec<(String, SubqueryId)>>,
    /// Where names of subqueries are used, and which ones these are.
    places: HashMap<Location, SubqueryId>,
}

#[derive(Clone)]
enum Used {
    Table(String),
    Subquery(SubqueryId),
}

impl TableNames {
    /// The subqueries that names in `FROM` stand for, by the places of these.
    pub(super) fn subqueries_in(query: &ast::Query) -> HashMap<Location, SubqueryId> {
        let mut names = TableNames::default();
        _ = walk(query, &mut names);
        names.places
    }

    /// Each of them once.
    pub(super) fn of(query: &ast::Query) -> Vec<String> {
        let mut names = TableNames::default();
        _ = walk(query, &mut names);
        let (mut found, mut next) = (vec![], vec![id(query)]);
        while let Some(subquery) = next.pop() {
            // A subquery can be used several times.
            for used in names.used.remove(&subquery).unwrap_or_default() {
                match used {
                    Used::Table(name) if !found.contains(&name) => found.push(name),
                    Used::Table(_) => {}
                    Used::Subquery(subquery) => next.push(subquery),
                }
            }
        }
        found
    }
}

/// Whether a subquery from `WITH RECURSIVE` uses its own name.
pub fn uses_itself(subquery: &ast::Cte) -> bool {
    let own = id(&subquery.query);
    let mut names = TableNames { named: vec![vec![(subquery.alias.name.value.to_lowercase(), own)]], ..TableNames::default() };
    _ = walk(&*subquery.query, &mut names);
    names.used.values().flatten().any(|used| matches!(used, Used::Subquery(subquery) if *subquery == own))
}

impl Visitor for TableNames {
    type Break = ();

    fn pre_visit_query(&mut self, query: &ast::Query) -> ControlFlow<()> {
        let before = self.in_with.remove(&id(query));
        if before.is_some() || self.around.is_empty() {
            self.around.push(id(query));
        }
        let mut named = before.unwrap_or_else(|| self.named.last().cloned().unwrap_or_default());
        let is_recursive = query.with.as_ref().is_some_and(|with| with.recursive);
        for ast::Cte { alias, query, .. } in query.with.iter().flat_map(|with| &with.cte_tables) {
            let own = (alias.name.value.to_lowercase(), id(query));
            // Otherwise, its own name in there means a table.
            let before = named.iter().cloned().chain(is_recursive.then(|| own.clone())).collect();
            self.in_with.insert(id(query), before);
            named.push(own);
        }
        self.named.push(named);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &ast::Query) -> ControlFlow<()> {
        self.named.pop();
        self.around.pop_if(|around| *around == id(query));
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, name: &ast::ObjectName) -> ControlFlow<()> {
        // Others aren't supported.
        if let ([ObjectNamePart::Identifier(name)], Some(around)) = (&name.0[..], self.around.last()) {
            let mut named = self.named.last().into_iter().flatten().rev();
            let used = match named.find(|(other, _)| *other == name.value.to_lowercase()) {
                Some((_, subquery)) => {
                    self.places.insert(name.span.start, *subquery);
                    Used::Subquery(*subquery)
                }
                None => Used::Table(name.value.clone()),
            };
            self.used.entry(*around).or_default().push(used);
        }
        ControlFlow::Continue(())
    }
}
