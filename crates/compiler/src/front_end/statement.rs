//! Parses SQL, and finds out what's in there before anything is known about the tables.

use super::{Clauses, outside, subqueries::{Carried, Context, id}, unsupported};
use crate::{Error, Known, Origin, Program, Query, Result, Schema, SubqueryId};
use sqlparser::{
    ast::{self, ObjectNamePart, SetExpr, Visit, VisitMut, Visitor, VisitorMut},
    dialect::{Dialect, DuckDbDialect, Precedence},
    parser::{Parser, ParserError},
    tokenizer::{Location, Token, TokenWithSpan, Tokenizer},
};
use std::{any::TypeId, collections::HashMap, ops::ControlFlow};

/// A statement in SQL. Whenever more is known about its subqueries, it can be turned into a program again.
pub struct Statement {
    query: Box<ast::Query>,
    tables: Vec<String>,
}

impl Statement {
    pub fn new(sql: &str) -> Result<Statement> {
        let mut statements = statements(sql)?;
        let (Some(ast::Statement::Query(mut query)), None) = (statements.pop(), statements.pop()) else { return unsupported("anything but a single query") };
        _ = VisitMut::visit(&mut query, &mut OnlySelects::default());
        let tables = TableNames::of(&query);
        Ok(Statement { query, tables })
    }

    /// The names of all tables, each of them once.
    pub fn tables(&self) -> &[String] {
        &self.tables
    }

    /// Everything that has to run. The schemas are in the order of the tables.
    pub fn program(&self, schemas: &[Schema], known: &Known) -> Result<Program> {
        let mut marked: Option<Box<ast::Query>> = None;
        loop {
            let context = Context::new(&self.tables, schemas, known);
            let query = marked.as_ref().unwrap_or(&self.query);
            let root = Clauses::new(query, &[]).and_then(|clauses| clauses.resolve(&context, None, &Carried::default()));
            if let Some(at) = context.found_outside() {
                outside::mark(marked.get_or_insert_with(|| self.query.clone()), at);
                continue;
            }
            let root = context.add(root?);
            let (queries, first) = context.into_queries();
            return Ok(Program::new(queries, root, first));
        }
    }
}

/// For a statement that is a single query, also after merging its subqueries. `schema_of` looks up a table by name. It's called once
/// for each of them.
pub fn parse<E: From<Error>>(sql: &str, schema_of: impl FnMut(&str) -> std::result::Result<Schema, E>) -> std::result::Result<Query, E> {
    let statement = Statement::new(sql)?;
    let schemas = statement.tables.iter().map(|name| &name[..]).map(schema_of).collect::<std::result::Result<Vec<Schema>, E>>()?;
    let mut program = statement.program(&schemas, &Known::default())?;
    let query = program.queries.swap_remove(program.root);
    let is_only = program.first.is_empty() && !query.plan.tables().iter().any(|(origin, _)| matches!(origin, Origin::Query(_)));
    if is_only { Ok(query) } else { Ok(unsupported("subqueries that have to run on their own")?) }
}

/// SQL as in DuckDB, with a few exceptions. Everything else that a query could need is the same as in [`DuckDbDialect`].
#[derive(Debug)]
struct QueryDialect;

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

    /// `->` and `->>` come before all other operators, also before `::`. So `n->>'x' = 'a'` compares the field, and `n->'x'::INTEGER` casts
    /// it. In DuckDB, they come last, and in PostgreSQL somewhere in the middle, where both would cast the key.
    fn get_next_precedence(&self, parser: &Parser) -> Option<std::result::Result<u8, ParserError>> {
        let is_arrow = matches!(parser.peek_token_ref().token, Token::Arrow | Token::LongArrow);
        is_arrow.then(|| Ok(self.prec_value(Precedence::DoubleColon) + 1))
    }

    /// Otherwise, `count(a = 1)` is a function with an argument that's called `a`. DuckDB itself doesn't have that either.
    fn supports_named_fn_args_with_eq_operator(&self) -> bool {
        false
    }

    /// Otherwise, `n->'x'` is one.
    fn supports_lambda_functions(&self) -> bool {
        false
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

    as_in_duckdb! {
        allow_extract_single_quotes support_map_literal_syntax supports_aggregate_order_by_with_empty_args supports_array_typedef_with_brackets
        supports_bitwise_shift_operators supports_comma_separated_trim supports_comparison_in_between_low_bound supports_cte_materialization
        supports_dictionary_syntax supports_filter_during_aggregation supports_from_first_select supports_group_by_expr
        supports_named_fn_args_with_assignment_operator supports_nested_comments supports_notnull_operator supports_numeric_literal_underscores
        supports_order_by_all supports_select_wildcard_exclude supports_select_wildcard_replace supports_tilde_like_match_operator
        supports_trailing_commas
    }
}

/// How deep expressions and subqueries can be. Each subquery takes about three of these.
const DEEPEST: usize = 500;

fn statements(sql: &str) -> std::result::Result<Vec<ast::Statement>, ParserError> {
    let tokens = Tokenizer::new(&QueryDialect, sql).tokenize_with_location()?;
    // The parser doesn't know this type in front of a string, but it knows another name for it.
    let is_name = |token: &Token| matches!(token, Token::Word(word) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case("timestamp_ns"));
    let mut result = vec![];
    for (i, token) in tokens.iter().enumerate() {
        let next = tokens[i + 1..].iter().find(|token| !matches!(token.token, Token::Whitespace(_)));
        if is_name(&token.token) && next.is_some_and(|next| matches!(next.token, Token::SingleQuotedString(_))) {
            let words = [Token::make_keyword("TIMESTAMP"), Token::LParen, Token::Number("9".into(), false), Token::RParen];
            result.extend(words.map(|word| TokenWithSpan::new(word, token.span)));
        } else {
            result.push(token.clone());
        }
    }
    Parser::new(&QueryDialect).with_recursion_limit(DEEPEST).with_tokens_with_locations(result).parse_statements()
}

/// Turns everything that isn't a `SELECT` into one. So `VALUES (1), (2) LIMIT 1` becomes `SELECT * FROM (VALUES (1), (2)) LIMIT 1`.
#[derive(Default)]
struct OnlySelects {
    /// The addresses of subqueries in `FROM` that are only a list of values, which stay as they are.
    in_from: Vec<usize>,
    /// How many were added.
    added: u64,
}

fn address(query: &ast::Query) -> usize {
    std::ptr::from_ref(query).addr()
}

impl VisitorMut for OnlySelects {
    type Break = ();

    fn pre_visit_table_factor(&mut self, table: &mut ast::TableFactor) -> ControlFlow<()> {
        if let ast::TableFactor::Derived { subquery, .. } = table
            && matches!(&*subquery.body, SetExpr::Values(values) if values.to_string() == subquery.to_string())
        {
            self.in_from.push(address(subquery));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
        while let SetExpr::Query(inner) = &*query.body
            && query.to_string() == format!("({inner})")
        {
            *query = (**inner).clone();
        }
        if matches!(*query.body, SetExpr::Values(_) | SetExpr::Query(_)) && !self.in_from.contains(&address(query)) {
            let mut all = statements("SELECT * FROM (SELECT 1)").expect("it's valid");
            let Some(ast::Statement::Query(mut all)) = all.pop() else { unreachable!("it's a query") };
            std::mem::swap(&mut all.body, &mut query.body);
            let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
            // A place that nothing else has, because lines start at 1.
            self.added += 1;
            select.select_token.0.span.start = Location { line: 0, column: self.added };
            let ast::TableFactor::Derived { subquery, .. } = &mut select.from[0].relation else { unreachable!("it's a subquery") };
            *subquery = all;
        }
        ControlFlow::Continue(())
    }
}

/// Finds the tables that a query reads, also in its subqueries. What's in `WITH` only counts if something uses it.
#[derive(Default)]
struct TableNames {
    /// What's used by each subquery in `WITH`, and by the whole query, including the subqueries in it that have no name.
    used: HashMap<SubqueryId, Vec<Used>>,
    /// Those around the current place.
    around: Vec<SubqueryId>,
    /// The names that each of the queries around the current place can use, with their subqueries.
    named: Vec<Vec<(String, SubqueryId)>>,
    /// The same for the subqueries in `WITH`, which can only use those before them.
    in_with: HashMap<SubqueryId, Vec<(String, SubqueryId)>>,
}

#[derive(Clone)]
enum Used {
    Table(String),
    Subquery(SubqueryId),
}

impl TableNames {
    /// Each of them once.
    fn of(query: &ast::Query) -> Vec<String> {
        let mut names = TableNames::default();
        _ = Visit::visit(query, &mut names);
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

impl Visitor for TableNames {
    type Break = ();

    fn pre_visit_query(&mut self, query: &ast::Query) -> ControlFlow<()> {
        let before = self.in_with.remove(&id(query));
        if before.is_some() || self.around.is_empty() {
            self.around.push(id(query));
        }
        let mut named = before.unwrap_or_else(|| self.named.last().cloned().unwrap_or_default());
        for ast::Cte { alias, query, .. } in query.with.iter().flat_map(|with| &with.cte_tables) {
            self.in_with.insert(id(query), named.clone());
            named.push((alias.name.value.to_lowercase(), id(query)));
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
                Some((_, subquery)) => Used::Subquery(*subquery),
                None => Used::Table(name.value.clone()),
            };
            self.used.entry(*around).or_default().push(used);
        }
        ControlFlow::Continue(())
    }
}
