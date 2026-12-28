//! Several statements, separated by semicolons: any number of queries, with views in between.
//!
//! ```text
//! CREATE VIEW a AS SELECT ...; SELECT ... FROM a        →  WITH a AS (SELECT ...) SELECT ... FROM a
//! ```
//!
//! A view only exists within the script, so it's the same as a name from `WITH` in every query that uses it. That also goes for views that use others. All statements are
//! parsed before the first one runs. So a mistake in a later one doesn't waste any time.

use super::{
    depth,
    statement::{Statement, TableNames, parsed, tokenized, with_syntax},
    unsupported,
};
use crate::{Error, Result, Zone};
use sqlparser::{
    ast::{self, Ident},
    tokenizer::{Token, TokenWithSpan},
};
use std::collections::HashMap;

/// A statement that returns something.
pub enum Command {
    Query(Statement),
    /// `DESCRIBE`, about the columns of the result.
    Describe(Statement),
    /// `EXPLAIN`, or with `runs`, `EXPLAIN ANALYZE`.
    Explain { statement: Statement, runs: bool },
}

impl Command {
    pub fn statement(&self) -> &Statement {
        match self {
            Command::Query(statement) | Command::Describe(statement) | Command::Explain { statement, .. } => statement,
        }
    }
}

struct View {
    query: Box<ast::Query>,
    /// Names for its columns, if they get others.
    columns: Vec<Ident>,
    /// About its text, see [`Words`] and [`depth::most_nodes`].
    words: Words,
    nodes: usize,
}

/// What's anywhere in a statement.
#[derive(Clone, Copy, Default)]
struct Words {
    file_name: bool,
    filter: bool,
}

impl Words {
    fn of(tokens: &[TokenWithSpan]) -> Words {
        let has_word = |words: &[&str]| tokens.iter().any(|token| matches!(&token.token, Token::Word(word) if words.iter().any(|other| word.value.eq_ignore_ascii_case(other))));
        Words { file_name: has_word(&["filename"]), filter: has_word(&["where", "on", "using", "qualify", "having"]) }
    }

    fn and(self, other: Words) -> Words {
        Words { file_name: self.file_name || other.file_name, filter: self.filter || other.filter }
    }
}

/// Everything in a script that returns something. The time zone is the one of the session.
pub fn commands(sql: &str, zone: Zone) -> Result<Vec<Command>> {
    let (mut views, mut commands) = (Views::default(), vec![]);
    for tokens in tokenized(sql)?.split(|token| token.token == Token::SemiColon) {
        let mut tokens = Tokens(tokens);
        if tokens.peek().is_none() {
            continue;
        }
        let first = tokens.0;
        if tokens.take("create") {
            views.create(tokens)?;
        } else if tokens.take("drop") {
            views.drop(tokens)?;
        } else if tokens.take("describe") || tokens.take("desc") {
            commands.push(Command::Describe(views.statement(tokens.of_table_or_query(), zone)?));
        } else if tokens.take("explain") {
            let runs = tokens.take("analyze") || tokens.take("analyse");
            commands.push(Command::Explain { statement: views.statement(tokens.0.to_vec(), zone)?, runs });
        } else if ["select", "from", "with", "values"].iter().any(|word| tokens.is_next(word)) || tokens.peek().is_some_and(|token| token.token == Token::LParen) {
            commands.push(Command::Query(views.statement(first.to_vec(), zone)?));
        } else {
            let word = tokens.peek().expect("it isn't empty").token.to_string();
            return unsupported(format!("a statement that starts with `{word}`. There are queries, `CREATE VIEW`, `DROP VIEW`, `DESCRIBE` and `EXPLAIN`"));
        }
    }
    Ok(commands)
}

/// By their names, in lowercase.
#[derive(Default)]
struct Views(HashMap<String, View>);

impl Views {
    /// Everything after `CREATE`.
    fn create(&mut self, mut tokens: Tokens) -> Result<()> {
        let replaces = tokens.take("or") && tokens.expect("replace")?;
        // All of them are gone after the script.
        let _ = tokens.take("temporary") || tokens.take("temp");
        if !tokens.take("view") {
            return unsupported("`CREATE` of anything but views, because nothing is stored");
        }
        let unless_there = tokens.take("if") && tokens.expect("not")? && tokens.expect("exists")?;
        let name = tokens.name()?;
        let mut columns = vec![];
        if tokens.take_token(&Token::LParen) {
            loop {
                columns.push(tokens.name()?);
                if !tokens.take_token(&Token::Comma) {
                    break;
                }
            }
            if !tokens.take_token(&Token::RParen) {
                return tokens.unexpected("`)`");
            }
        }
        tokens.expect("as")?;
        let key = name.value.to_lowercase();
        if self.0.contains_key(&key) && !replaces {
            return if unless_there { Ok(()) } else { unsupported(format!("a second view called `{name}`. `CREATE OR REPLACE VIEW` replaces the first one")) };
        }
        let (words, nodes) = (Words::of(tokens.0), depth::most_nodes(tokens.0));
        self.0.insert(key, View { query: with_syntax(tokens.0.to_vec())?, columns, words, nodes });
        Ok(())
    }

    /// Everything after `DROP`.
    fn drop(&mut self, mut tokens: Tokens) -> Result<()> {
        if !tokens.take("view") {
            return unsupported("`DROP` of anything but views");
        }
        let if_there = tokens.take("if") && tokens.expect("exists")?;
        let name = tokens.name()?;
        if tokens.peek().is_some() {
            return tokens.unexpected("the end of the statement");
        }
        if self.0.remove(&name.value.to_lowercase()).is_none() && !if_there {
            return Err(Error::UnknownView(name.value));
        }
        Ok(())
    }

    /// A query with all views that it needs.
    fn statement(&self, tokens: Vec<TokenWithSpan>, zone: Zone) -> Result<Statement> {
        let mut words = Words::of(&tokens);
        let mut query = with_syntax(tokens)?;
        let mut needed = vec![];
        self.add_needed(&query, &mut vec![], &mut needed)?;
        let nodes = needed.iter().map(|name| self.0[name].nodes).sum();
        if !needed.is_empty() {
            let mut with = parsed("WITH a AS (SELECT 1) SELECT 1").with.expect("it's there");
            let named = with.cte_tables.pop().expect("there's one");
            with.cte_tables.extend(needed.iter().map(|name| {
                let View { query, columns, words: own, .. } = &self.0[name];
                words = words.and(*own);
                let mut named = named.clone();
                named.alias.name = Ident::with_quote('"', name);
                named.alias.columns = columns.iter().map(|name| ast::TableAliasColumnDef { name: name.clone(), data_type: None }).collect();
                named.query = query.clone();
                named
            }));
            let has_own = |name: &String| query.with.iter().flat_map(|with| &with.cte_tables).any(|own| own.alias.name.value.eq_ignore_ascii_case(name));
            if needed.iter().any(has_own) {
                // Its own names only hide those of views within the query. So these get a `WITH` around it.
                let mut around = parsed("SELECT 1");
                *around.body = ast::SetExpr::Query(query);
                query = around;
            }
            match &mut query.with {
                Some(own) => drop(own.cte_tables.splice(0..0, with.cte_tables)),
                None => query.with = Some(with),
            }
        }
        depth::while_parsing(nodes, || Statement::of(query, zone, words.file_name && words.filter))
    }

    /// Adds the names of all views that a query needs, each of them after those that it uses itself. `around` are the ones that this query is a part of.
    fn add_needed(&self, query: &ast::Query, around: &mut Vec<String>, needed: &mut Vec<String>) -> Result<()> {
        for name in TableNames::of(query).into_iter().map(|name| name.to_lowercase()) {
            let Some(view) = self.0.get(&name).filter(|_| !needed.contains(&name)) else { continue };
            if around.contains(&name) {
                return unsupported(format!("the view `{name}`, because it uses itself"));
            }
            around.push(name);
            self.add_needed(&view.query, around, needed)?;
            needed.extend(around.pop());
        }
        Ok(())
    }
}

/// What's left of a statement.
struct Tokens<'a>(&'a [TokenWithSpan]);

impl Tokens<'_> {
    fn peek(&mut self) -> Option<&TokenWithSpan> {
        while let [TokenWithSpan { token: Token::Whitespace(_), .. }, rest @ ..] = self.0 {
            self.0 = rest;
        }
        self.0.first()
    }

    fn is_next(&mut self, word: &str) -> bool {
        self.peek().is_some_and(|token| matches!(&token.token, Token::Word(own) if own.quote_style.is_none() && own.value.eq_ignore_ascii_case(word)))
    }

    /// Whether this word comes next. Then it goes on after it.
    fn take(&mut self, word: &str) -> bool {
        let is_next = self.is_next(word);
        self.0 = &self.0[is_next as usize..];
        is_next
    }

    fn take_token(&mut self, token: &Token) -> bool {
        let is_next = self.peek().is_some_and(|next| next.token == *token);
        self.0 = &self.0[is_next as usize..];
        is_next
    }

    /// The same if nothing else can come next.
    fn expect(&mut self, word: &str) -> Result<bool> {
        if self.take(word) { Ok(true) } else { self.unexpected(&format!("`{}`", word.to_uppercase())) }
    }

    fn unexpected<T>(&mut self, expected: &str) -> Result<T> {
        let found = self.peek().map_or("the end".into(), |token| format!("`{}`", token.token));
        unsupported(format!("{found} in place of {expected}"))
    }

    fn name(&mut self) -> Result<Ident> {
        let name = match self.peek().map(|token| &token.token) {
            Some(Token::Word(word)) => Ident { value: word.value.clone(), quote_style: word.quote_style, span: self.0[0].span },
            _ => return self.unexpected("a name"),
        };
        self.0 = &self.0[1..];
        if self.take_token(&Token::Period) { unsupported("names with a schema") } else { Ok(name) }
    }

    /// `DESCRIBE a` is about `FROM a`.
    fn of_table_or_query(mut self) -> Vec<TokenWithSpan> {
        let is_query = ["select", "from", "with", "values"].iter().any(|word| self.is_next(word)) || self.peek().is_some_and(|token| token.token == Token::LParen);
        let from = self.peek().filter(|_| !is_query).map(|first| TokenWithSpan::new(Token::make_keyword("FROM"), first.span));
        from.into_iter().chain(self.0.iter().cloned()).collect()
    }
}
