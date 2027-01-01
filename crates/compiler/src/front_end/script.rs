//! Several statements, separated by semicolons: any number of queries, with views and temporary tables in between.
//!
//! ```text
//! CREATE VIEW a AS SELECT ...; SELECT ... FROM a        →  WITH a AS (SELECT ...) SELECT ... FROM a
//! ```
//!
//! A view only exists within the script, so it's the same as a name from `WITH` in every query that uses it. That also goes for views that use others. All statements are
//! parsed before the first one runs. So a mistake in a later one doesn't waste any time.
//!
//! A temporary table is stored in memory until the script ends. In a query, it's a table like any other.

use super::{attached::{self, Attach}, copy::{self, CopyTo}, depth, file_names, random, statement::{Statement, TableNames, parsed, tokenized, with_attached}, unsupported, file_options::Formats};
use crate::{Error, Result, Zone};
use sqlparser::{
    ast::{self, Ident},
    tokenizer::{Token, TokenWithSpan},
};
use std::{cell::Cell, collections::{HashMap, HashSet}};

/// A file whose statements run before each call, usually `~/.config/asmsql/init.sql`. It only has `ATTACH` and `CREATE VIEW`.
#[derive(Clone, Debug)]
pub struct Init {
    /// What errors call it.
    pub name: String,
    pub sql: String,
}

/// A command, and what helps to say where a mistake is if it fails.
pub struct Entry {
    pub command: Command,
    /// The views of the [`Init`] that it uses, as in [`Command::View`]. Nobody has checked them before, because that could open a connection, although no statement needs it.
    pub views: Vec<(String, Statement)>,
    /// Whether it comes from the [`Init`] itself.
    pub is_first: bool,
}

/// A statement that something runs for.
pub enum Command {
    Query(Statement),
    /// `CREATE VIEW`. Nothing is returned, but it's an error if there's a mistake in the view. The statement is a query for all of its columns, so it also finds
    /// mistakes in the views that this one uses. `place` is what the error says about where it is.
    View { place: String, statement: Statement },
    /// `CREATE TEMP TABLE`, with the rows of a query. The name is in lowercase, and the first columns can get other names.
    Table { name: String, columns: Vec<String>, statement: Statement },
    /// `DROP TABLE`. The name is in lowercase.
    DropTable(String),
    Attach(Attach),
    /// `DESCRIBE`, about the columns of the result.
    Describe(Statement),
    /// `EXPLAIN`, or with `runs`, `EXPLAIN ANALYZE`. The statement can be a query or `COPY`.
    Explain { statement: Statement, to: Option<CopyTo>, runs: bool },
    /// `COPY ... TO`. The result is a single number, which says how many rows there are.
    Copy { statement: Statement, to: CopyTo },
}

impl Command {
    pub fn statement(&self) -> Option<&Statement> {
        match self {
            Command::Query(statement) | Command::View { statement, .. } | Command::Table { statement, .. } | Command::Describe(statement) | Command::Explain { statement, .. } | Command::Copy { statement, .. } => Some(statement),
            Command::DropTable(_) | Command::Attach(_) => None,
        }
    }

    pub fn returns_rows(&self) -> bool {
        !matches!(self, Command::View { .. } | Command::Table { .. } | Command::DropTable(_) | Command::Attach(_)) && !matches!(self, Command::Copy { to, .. } if to.is_output())
    }
}

struct View {
    /// As it was written.
    name: String,
    query: Box<ast::Query>,
    /// The names of all tables and views that it uses, in lowercase.
    tables: Vec<String>,
    /// Names for its columns, if they get others.
    columns: Vec<Ident>,
    has_filters: bool,
    /// Whether it comes from the [`Init`].
    is_first: bool,
}

/// Whether there may be a filter anywhere in a statement.
fn has_filters(tokens: &[TokenWithSpan]) -> bool {
    let words = ["where", "on", "using", "qualify", "having"];
    tokens.iter().any(|token| matches!(&token.token, Token::Word(word) if words.iter().any(|other| word.value.eq_ignore_ascii_case(other))))
}

/// Everything in a script that something has to run for. The time zone is the one of the session, and `functions` are those in `FROM` that send a whole query to a source, in lowercase.
pub fn commands(sql: &str, init: Option<&Init>, zone: Zone, formats: Formats, functions: &[&str]) -> Result<Vec<Entry>> {
    let about_quotes = |sql: &str, error: Error| if let Error::Syntax(_) = error { file_names::without_quotes(sql, formats).unwrap_or(error) } else { error };
    let in_init = |Init { name, sql }: &Init, error: Error| Error::InFile { name: name.clone(), error: Box::new(about_quotes(sql, error)) };
    let first = init.map_or(Ok(vec![]), |init| tokenized(&init.sql).map_err(|error| in_init(init, error)))?;
    let tokens = tokenized(sql).map_err(|error| about_quotes(sql, error))?;
    let [first, statements] = [&first, &tokens].map(|tokens| tokens.split(|token| token.token == Token::SemiColon).collect::<Vec<_>>());
    let nodes = first.iter().chain(&statements).map(|tokens| depth::most_nodes(tokens)).max().unwrap_or(0);
    // Whatever goes through a syntax tree calls itself, also when it's copied or dropped. Only the ones that this returns can't be too deep.
    depth::while_parsing(nodes, || {
        let seed = Cell::new(random::any_seed());
        let mut script = Script { views: HashMap::new(), tables: HashSet::new(), attached: HashSet::new(), unchecked: vec![], used: vec![], entries: vec![], init, is_first: true, zone, formats, functions, seed };
        if let Some(init) = init {
            first.into_iter().try_for_each(|tokens| script.add_first(tokens)).map_err(|error| in_init(init, error))?;
        }
        script.is_first = false;
        statements.into_iter().try_for_each(|tokens| script.add(tokens)).and_then(|()| script.check_views()).map_err(|error| about_quotes(sql, error))?;
        Ok(script.entries)
    })
}

struct Script<'a> {
    /// By their names, in lowercase.
    views: HashMap<String, View>,
    /// The names of the temporary tables that are there after the last command, in lowercase.
    tables: HashSet<String>,
    /// The same for what was attached.
    attached: HashSet<String>,
    /// The names of the views since the last command. If one of them uses another one, a single command is enough for both. With hundreds of views where each one uses the
    /// one before, their statements would be very large otherwise.
    unchecked: Vec<String>,
    /// The views of the [`Init`] that the last statement uses.
    used: Vec<String>,
    entries: Vec<Entry>,
    init: Option<&'a Init>,
    /// Whether this is still about the [`Init`].
    is_first: bool,
    zone: Zone,
    formats: Formats<'a>,
    functions: &'a [&'a str],
    /// The one of the last statement, see [`random`].
    seed: Cell<i64>,
}

impl Script<'_> {
    fn add(&mut self, tokens: &[TokenWithSpan]) -> Result<()> {
        self.add_statement(Tokens(tokens)).map_err(|error| attached::is_missing_semicolon(tokens, error))
    }

    /// The same for the [`Init`].
    fn add_first(&mut self, tokens: &[TokenWithSpan]) -> Result<()> {
        self.add(tokens)?;
        if self.entries.last().is_some_and(|entry| !matches!(entry.command, Command::Attach(_))) {
            return unsupported("anything but `ATTACH` and `CREATE VIEW` in a file that runs before each call");
        }
        for name in self.unchecked.drain(..) {
            let view = self.views.get_mut(&name).expect("it was created right now");
            view.is_first = true;
            random::as_in_other_file(&mut view.query);
        }
        Ok(())
    }

    fn push(&mut self, command: Command) -> Result<()> {
        let used = std::mem::take(&mut self.used);
        let views = self.checks(used)?;
        self.entries.push(Entry { command, views, is_first: self.is_first });
        Ok(())
    }

    fn add_statement(&mut self, mut tokens: Tokens) -> Result<()> {
        if tokens.peek().is_none() {
            return Ok(());
        }
        let first = tokens.0;
        if tokens.take("create") {
            return self.create(tokens);
        } else if tokens.take("drop") {
            return self.drop(tokens);
        }
        self.check_views()?;
        if tokens.take("attach") {
            let attach = attached::parse(tokens)?;
            if !self.attached.insert(attach.name.clone()) {
                return unsupported("`ATTACH` with the same name twice");
            }
            return self.push(Command::Attach(attach));
        }
        let command = if tokens.take("describe") || tokens.take("desc") {
            Command::Describe(self.statement(tokens.of_table_or_query())?)
        } else if tokens.take("explain") {
            let runs = tokens.take("analyze") || tokens.take("analyse");
            if tokens.take("copy") {
                let (statement, to) = self.copy(tokens)?;
                Command::Explain { statement, to: Some(to), runs }
            } else {
                Command::Explain { statement: self.statement(tokens.0.to_vec())?, to: None, runs }
            }
        } else if tokens.take("copy") {
            let (statement, to) = self.copy(tokens)?;
            Command::Copy { statement, to }
        } else if tokens.starts_query() {
            Command::Query(self.statement(first.to_vec())?)
        } else {
            // Something in quotes could be a URL with a password.
            let start = match &tokens.peek().expect("it isn't empty").token {
                Token::Word(word) if word.quote_style.is_none() => format!("starts with `{word}`"),
                _ => "doesn't start with a word".into(),
            };
            return unsupported(format!("a statement that {start}. There are queries, `CREATE VIEW`, `CREATE TEMP TABLE`, `DROP`, `ATTACH`, `COPY ... TO`, `DESCRIBE`, `SUMMARIZE` and `EXPLAIN`"));
        };
        self.push(command)
    }

    /// Everything after `COPY`.
    fn copy(&mut self, tokens: Tokens) -> Result<(Statement, CopyTo)> {
        let (query, file) = copy::split(tokens)?;
        Ok((self.statement(query)?, CopyTo::parse(file)?))
    }

    /// Adds the commands that look for mistakes in the latest views.
    fn check_views(&mut self) -> Result<()> {
        let unchecked = std::mem::take(&mut self.unchecked);
        for (place, statement) in self.checks(unchecked)? {
            self.entries.push(Entry { command: Command::View { place, statement }, views: vec![], is_first: self.is_first });
        }
        Ok(())
    }

    /// Statements that find mistakes in these views, each with what the error says about where it is. If a view uses another one, a single statement is enough for both.
    fn checks(&mut self, mut names: Vec<String>) -> Result<Vec<(String, Statement)>> {
        let used: HashSet<String> = names.iter().flat_map(|name| self.views[name].tables.iter().filter(move |table| *table != name)).cloned().collect();
        names.retain(|name| !used.contains(name));
        let check = |name: String| {
            let view = &self.views[&name];
            let file = self.init.filter(|_| view.is_first).map_or(String::new(), |init| format!(" of {}", init.name));
            let uses_others = view.tables.iter().any(|table| self.views.contains_key(table));
            let place = format!("the view `{}`{file}{}", view.name, if uses_others { " or one that it uses" } else { "" });
            Ok((place, self.statement(tokenized(&format!("FROM {}", Ident::with_quote('"', name)))?)?))
        };
        let checks = names.into_iter().map(check).collect();
        self.used.clear();
        checks
    }

    /// Everything after `CREATE`.
    fn create(&mut self, mut tokens: Tokens) -> Result<()> {
        let replaces = tokens.take("or") && tokens.expect("replace")?;
        let is_temporary = tokens.take("temporary") || tokens.take("temp");
        let is_table = tokens.take("table");
        if is_table && !is_temporary {
            return unsupported("`CREATE TABLE`, because nothing is stored after the last statement. `CREATE TEMP TABLE ... AS SELECT` makes a table that's there until then");
        }
        // Views are gone after the script in any case.
        if !is_table && !tokens.take("view") {
            return unsupported("`CREATE` of anything but views and temporary tables, because nothing is stored after the last statement");
        }
        let unless_there = tokens.take("if") && tokens.expect("not")? && tokens.expect("exists")?;
        let name = tokens.name()?;
        let has_columns = tokens.peek().is_some_and(|token| token.token == Token::LParen);
        let columns = match if has_columns { tokens.names() } else { Ok(vec![]) } {
            Err(_) if is_table => return unsupported(format!("`CREATE TEMP TABLE {name}` with types. Its rows and types come from a query, as in `CREATE TEMP TABLE {name} AS SELECT ...`")),
            columns => columns?,
        };
        tokens.expect("as")?;
        let key = name.value.to_lowercase();
        let (is_there, kind) = if is_table { (self.tables.contains(&key), "TEMP TABLE") } else { (self.views.contains_key(&key), "VIEW") };
        if if is_table { self.views.contains_key(&key) } else { self.tables.contains(&key) } {
            return unsupported(format!("a view and a table that are both called `{name}`"));
        }
        if is_there && !replaces {
            let what = if is_table { "table" } else { "view" };
            return if unless_there { Ok(()) } else { unsupported(format!("a second {what} called `{name}`. `CREATE OR REPLACE {kind}` replaces the first one")) };
        }
        if is_table {
            // Those before are about what was there before.
            self.check_views()?;
            let statement = self.statement(tokens.0.to_vec())?;
            self.push(Command::Table { name: key.clone(), columns: columns.into_iter().map(|name| name.value).collect(), statement })?;
            self.tables.insert(key);
            return Ok(());
        }
        let (has_filters, query) = (has_filters(tokens.0), with_attached(tokens.0.to_vec(), &self.attached, self.functions)?);
        // The others are about what had this name before.
        if is_there || self.unchecked.iter().any(|name| self.views[name].tables.contains(&key)) {
            self.check_views()?;
        }
        let tables = names_of_tables(&query);
        self.views.insert(key.clone(), View { name: name.value, query, tables, columns, has_filters, is_first: false });
        self.unchecked.push(key);
        Ok(())
    }

    /// Everything after `DROP`.
    fn drop(&mut self, mut tokens: Tokens) -> Result<()> {
        let is_table = tokens.take("table");
        if !is_table && !tokens.take("view") {
            return unsupported("`DROP` of anything but views and temporary tables");
        }
        let if_there = tokens.take("if") && tokens.expect("exists")?;
        let name = tokens.name()?;
        if tokens.peek().is_some() {
            return tokens.unexpected("the end of the statement");
        }
        self.check_views()?;
        let key = name.value.to_lowercase();
        match if is_table { self.tables.remove(&key) } else { self.views.remove(&key).is_some() } {
            true if is_table => self.push(Command::DropTable(key))?,
            true => {}
            false if if_there => {}
            false => return Err(if is_table { Error::UnknownTemporary(name.value) } else { Error::UnknownView(name.value) }),
        }
        Ok(())
    }

    /// A query with all views that it needs.
    fn statement(&mut self, tokens: Vec<TokenWithSpan>) -> Result<Statement> {
        let mut has_filters = has_filters(&tokens);
        let mut query = with_attached(tokens, &self.attached, self.functions)?;
        let needed = self.needed(&names_of_tables(&query))?;
        self.used = needed.iter().filter(|name| self.views[*name].is_first).cloned().collect();
        if !needed.is_empty() {
            let mut with = parsed("WITH a AS (SELECT 1) SELECT 1").with.expect("it's there");
            let named = with.cte_tables.pop().expect("there's one");
            let mut add = |name: &str, of: &str, query: ast::Query| {
                let View { columns, has_filters: own, .. } = &self.views[of];
                has_filters |= own;
                let mut named = named.clone();
                named.alias.name = Ident::with_quote('"', name);
                named.alias.columns = columns.iter().map(|name| ast::TableAliasColumnDef { name: name.clone(), data_type: None }).collect();
                *named.query = query;
                with.cte_tables.push(named);
            };
            let mut copies = random::Copies::new(needed.iter().map(|name| (&name[..], &*self.views[name].query, &self.views[name].tables[..])));
            for name in &needed {
                let mut query = (*self.views[name].query).clone();
                copies.separate(&mut query).into_iter().for_each(|copy| add(&copy.name, copy.of, copy.query));
                add(name, name, query);
            }
            copies.separate(&mut query).into_iter().for_each(|copy| add(&copy.name, copy.of, copy.query));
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
        let statement = Statement::of(query, self.zone, self.formats, self.seed.get(), has_filters)?;
        self.seed.set(statement.seed());
        Ok(statement)
    }

    /// The names of all views that something with these tables needs, each of them after those that it uses itself.
    fn needed(&self, tables: &[String]) -> Result<Vec<String>> {
        let mut needed = vec![];
        // What's left of the tables, and before that, the same for the views that they are a part of.
        let (mut left, mut around) = (tables.iter(), vec![]);
        loop {
            match left.next() {
                Some(name) if let Some(view) = self.views.get(name).filter(|_| !needed.contains(name)) => {
                    if around.iter().any(|(_, other)| *other == name) {
                        return unsupported(format!("the view `{name}`, because it uses itself"));
                    }
                    around.push((std::mem::replace(&mut left, view.tables.iter()), name));
                }
                Some(_) => {}
                None => match around.pop() {
                    Some((others, done)) => {
                        needed.push(done.clone());
                        left = others;
                    }
                    None => return Ok(needed),
                },
            }
        }
    }
}

/// In lowercase, as views have the same name whatever the case is.
fn names_of_tables(query: &ast::Query) -> Vec<String> {
    TableNames::of(query).into_iter().map(|name| name.to_lowercase()).collect()
}

/// What's left of a statement.
#[derive(Clone, Copy)]
pub(super) struct Tokens<'a>(&'a [TokenWithSpan]);

impl<'a> Tokens<'a> {
    pub fn new(tokens: &'a [TokenWithSpan]) -> Self {
        Tokens(tokens)
    }

    /// From the next token on.
    pub fn rest(&mut self) -> &'a [TokenWithSpan] {
        self.peek();
        self.0
    }

    /// Goes on after the token that [`peek`](Self::peek) has returned.
    pub fn skip(&mut self) {
        self.0 = &self.0[1..];
    }

    pub fn peek(&mut self) -> Option<&TokenWithSpan> {
        while let [TokenWithSpan { token: Token::Whitespace(_), .. }, rest @ ..] = self.0 {
            self.0 = rest;
        }
        self.0.first()
    }

    pub fn is_next(&mut self, word: &str) -> bool {
        self.peek().is_some_and(|token| matches!(&token.token, Token::Word(own) if own.quote_style.is_none() && own.value.eq_ignore_ascii_case(word)))
    }

    /// Whether this word comes next. Then it goes on after it.
    pub fn take(&mut self, word: &str) -> bool {
        let is_next = self.is_next(word);
        self.0 = &self.0[is_next as usize..];
        is_next
    }

    pub fn take_token(&mut self, token: &Token) -> bool {
        let is_next = self.peek().is_some_and(|next| next.token == *token);
        self.0 = &self.0[is_next as usize..];
        is_next
    }

    /// The same if nothing else can come next.
    pub fn expect(&mut self, word: &str) -> Result<bool> {
        if self.take(word) { Ok(true) } else { self.unexpected(&format!("`{}`", word.to_uppercase())) }
    }

    pub fn unexpected<T>(&mut self, expected: &str) -> Result<T> {
        let found = self.peek().map_or("the end".into(), |token| format!("`{}`", token.token));
        unsupported(format!("{found} in place of {expected}"))
    }

    pub fn name(&mut self) -> Result<Ident> {
        let name = match self.peek().map(|token| &token.token) {
            Some(Token::Word(word)) => Ident { value: word.value.clone(), quote_style: word.quote_style, span: self.0[0].span },
            _ => return self.unexpected("a name"),
        };
        self.0 = &self.0[1..];
        if self.take_token(&Token::Period) { unsupported("names with a schema") } else { Ok(name) }
    }

    /// Names in brackets.
    pub fn names(&mut self) -> Result<Vec<Ident>> {
        self.skip();
        let mut names = vec![self.name()?];
        while self.take_token(&Token::Comma) {
            names.push(self.name()?);
        }
        if self.take_token(&Token::RParen) { Ok(names) } else { self.unexpected("`)`") }
    }

    fn starts_query(&mut self) -> bool {
        let words = ["select", "from", "with", "values", "table", "pivot", "unpivot", "pivot_wider", "pivot_longer", "summarize"];
        words.iter().any(|word| self.is_next(word)) || self.peek().is_some_and(|token| token.token == Token::LParen)
    }

    /// `DESCRIBE a` is about `FROM a`, whatever it's called.
    pub fn of_table_or_query(mut self) -> Vec<TokenWithSpan> {
        let is_query = self.0.len() > 1 && self.starts_query();
        let from = self.peek().filter(|_| !is_query).map(|first| TokenWithSpan::new(Token::make_keyword("FROM"), first.span));
        from.into_iter().chain(self.0.iter().cloned()).collect()
    }
}
