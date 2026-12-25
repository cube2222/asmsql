//! Parses SQL, and finds out what's in there before anything is known about the tables.

use super::{Clauses, subqueries::{Context, id}, unsupported};
use crate::{Error, Known, Program, Query, Result, Schema, SubqueryId};
use dialect::QueryDialect;
use sqlparser::{
    ast::{self, ObjectNamePart, SetExpr, Visit, VisitMut, Visitor, VisitorMut},
    parser::{Parser, ParserError},
    tokenizer::{Token, TokenWithSpan, Tokenizer},
};
use std::{collections::HashMap, ops::ControlFlow};

/// A statement in SQL. Whenever more is known about its subqueries, it can be turned into a program again.
pub struct Statement {
    /// In a box, because subqueries are told apart by their addresses.
    query: Box<ast::Query>,
    tables: Vec<String>,
}

impl Statement {
    pub fn new(sql: &str) -> Result<Statement> {
        let mut statements = statements(sql)?;
        let (Some(ast::Statement::Query(mut query)), None) = (statements.pop(), statements.pop()) else { return unsupported("anything but a single query") };
        _ = query.visit(&mut OnlySelects { in_from: vec![] });
        let mut names = TableNames::default();
        _ = query.visit(&mut names);
        Ok(Statement { query, tables: names.found })
    }

    /// The names of all tables, each of them once.
    pub fn tables(&self) -> &[String] {
        &self.tables
    }

    /// Everything that has to run. The schemas are in the order of the tables.
    pub fn program(&self, schemas: &[Schema], known: &Known) -> Result<Program> {
        let context = Context::new(&self.tables, schemas, known);
        let root = Clauses::new(&self.query, &[])?.resolve(&context, None)?;
        let root = context.add(root);
        let (queries, first) = context.into_queries();
        Ok(Program::new(queries, root, first))
    }
}

/// For a statement that is a single query, also after merging its subqueries. `schema_of` looks up a table by name. It's called once
/// for each of them.
pub fn parse<E: From<Error>>(sql: &str, schema_of: impl FnMut(&str) -> std::result::Result<Schema, E>) -> std::result::Result<Query, E> {
    let statement = Statement::new(sql)?;
    let schemas = statement.tables.iter().map(|name| &name[..]).map(schema_of).collect::<std::result::Result<Vec<Schema>, E>>()?;
    let mut program = statement.program(&schemas, &Known::default())?;
    let query = program.queries.swap_remove(program.root);
    let is_only = program.first.is_empty() && !query.sources.iter().any(|source| matches!(source, crate::Source::Query(_)));
    if is_only { Ok(query) } else { Ok(unsupported("subqueries that have to run on their own")?) }
}

/// In a module of its own, because the macro needs the usual `Result`.
mod dialect {
    use sqlparser::{derive_dialect, dialect::DuckDbDialect};

    derive_dialect!(QueryDialect, DuckDbDialect, preserve_type_id = true, overrides = {
        // Otherwise, `count(a = 1)` is a function with an argument that's called `a`. DuckDB itself doesn't have that either.
        supports_named_fn_args_with_eq_operator = false,
    });
}

/// How deep expressions and subqueries can be. Each subquery takes about three of these.
const DEEPEST: usize = 500;

fn statements(sql: &str) -> std::result::Result<Vec<ast::Statement>, ParserError> {
    let tokens = Tokenizer::new(&QueryDialect::new(), sql).tokenize_with_location()?;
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
    Parser::new(&QueryDialect::new()).with_recursion_limit(DEEPEST).with_tokens_with_locations(result).parse_statements()
}

/// Turns everything that isn't a `SELECT` into one. So `VALUES (1), (2) LIMIT 1` becomes `SELECT * FROM (VALUES (1), (2)) LIMIT 1`.
struct OnlySelects {
    /// The subqueries of `FROM` that are only a list of values, which stay as they are.
    in_from: Vec<SubqueryId>,
}

impl VisitorMut for OnlySelects {
    type Break = ();

    fn pre_visit_table_factor(&mut self, table: &mut ast::TableFactor) -> ControlFlow<()> {
        if let ast::TableFactor::Derived { subquery, .. } = table
            && matches!(&*subquery.body, SetExpr::Values(values) if values.to_string() == subquery.to_string())
        {
            self.in_from.push(id(subquery));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
        while let SetExpr::Query(inner) = &*query.body
            && query.to_string() == format!("({inner})")
        {
            *query = (**inner).clone();
        }
        if matches!(*query.body, SetExpr::Values(_) | SetExpr::Query(_)) && !self.in_from.contains(&id(query)) {
            let mut all = statements("SELECT * FROM (SELECT 1)").expect("it's valid");
            let Some(ast::Statement::Query(mut all)) = all.pop() else { unreachable!("it's a query") };
            std::mem::swap(&mut all.body, &mut query.body);
            let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
            let ast::TableFactor::Derived { subquery, .. } = &mut select.from[0].relation else { unreachable!("it's a subquery") };
            *subquery = all;
        }
        ControlFlow::Continue(())
    }
}

/// The names in `FROM` that aren't those of subqueries in `WITH`.
#[derive(Default)]
struct TableNames {
    found: Vec<String>,
    /// The subqueries that can be used in each of the queries around the current place.
    named: Vec<Vec<String>>,
    /// The same for the ones in `WITH`, which can only use those before them.
    in_with: HashMap<SubqueryId, Vec<String>>,
}

impl Visitor for TableNames {
    type Break = ();

    fn pre_visit_query(&mut self, query: &ast::Query) -> ControlFlow<()> {
        let mut named = self.in_with.remove(&id(query)).unwrap_or_else(|| self.named.last().cloned().unwrap_or_default());
        for ast::Cte { alias, query, .. } in query.with.iter().flat_map(|with| &with.cte_tables) {
            self.in_with.insert(id(query), named.clone());
            named.push(alias.name.value.to_lowercase());
        }
        self.named.push(named);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
        self.named.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, name: &ast::ObjectName) -> ControlFlow<()> {
        // Others aren't supported.
        if let [ObjectNamePart::Identifier(name)] = &name.0[..] {
            let is_subquery = self.named.last().is_some_and(|named| named.contains(&name.value.to_lowercase()));
            if !is_subquery && !self.found.contains(&name.value) {
                self.found.push(name.value.clone());
            }
        }
        ControlFlow::Continue(())
    }
}
