//! Several statements, separated by semicolons: any number of queries, with views and temporary tables in between.
//!
//! ```text
//! CREATE VIEW a AS SELECT ...; SELECT ... FROM a        →  WITH a AS (SELECT ...) SELECT ... FROM a
//! ```
//!
//! A view is the same as a name from `WITH` in every query that uses it. That also goes for views that use others. All statements are parsed before the first one runs. So a mistake in a later one
//! doesn't waste any time.
//!
//! A temporary table is stored in memory. In a query, it's a table like any other. There are no others, so in a session, `CREATE TABLE` makes one as well.
//!
//! All of these last as long as their [`Names`]: a session can run several scripts, and each one knows what those before it have made.

use super::{attached::{self, Attach}, copy::{self, CopyTo}, depth, file_names, random, statement::{Statement, TableNames, parsed, tokenized, with_attached}, unsupported, file_options::Formats};
use crate::{Error, Result, Zone};
use sqlparser::{
    ast::{self, Ident},
    keywords::Keyword,
    tokenizer::{Token, TokenWithSpan},
};
use std::{cell::Cell, collections::{HashMap, HashSet}, mem::ManuallyDrop, sync::Arc};

/// A file whose statements run before all others, usually `~/.config/asmsql/init.sql`. It only has `ATTACH` and `CREATE VIEW`.
#[derive(Clone, Debug)]
pub struct Init {
    /// What errors call it.
    pub name: String,
    pub sql: String,
}

/// A command, and what helps to say where a mistake is if it fails.
pub struct Entry {
    pub command: Command,
    /// The views of an [`Init`] that it uses. Nobody has checked them before, because that could open a connection, although no statement needs it.
    pub views: Vec<ViewCheck>,
    /// The name of the [`Init`], if it comes from there.
    pub file: Option<String>,
}

/// A query for all columns of a view, which also finds mistakes in the views that this one uses. `place` is what the error says about where it is.
pub struct ViewCheck {
    pub place: String,
    pub statement: Statement,
}

/// A statement that something runs for.
pub enum Command {
    Query(Statement),
    /// `CREATE VIEW`. Nothing is returned, but it's an error if there's a mistake in the view. If one of several views after each other uses others of them, a single check is enough for all of these.
    /// Those of an [`Init`] have none.
    Views { views: Vec<Arc<View>>, check: Option<ViewCheck> },
    /// `DROP VIEW`. The name is in lowercase.
    DropView(String),
    /// `CREATE TEMP TABLE`, with the rows of a query. The name is in lowercase, and the first columns can get other names.
    Table { name: String, columns: Vec<String>, statement: Statement },
    /// `DROP TABLE`. The name is in lowercase.
    DropTable(String),
    Attach(Attach),
    /// `DETACH`. The name is in lowercase.
    Detach(String),
    /// `SHOW TABLES`, with the views in the order of their names. It can also be only about something that was attached.
    ShowTables { views: Vec<String>, of: Option<String> },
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
            Command::Views { check, .. } => check.as_ref().map(|check| &check.statement),
            Command::Query(statement) | Command::Table { statement, .. } | Command::Describe(statement) | Command::Explain { statement, .. } | Command::Copy { statement, .. } => Some(statement),
            Command::DropView(_) | Command::DropTable(_) | Command::Attach(_) | Command::Detach(_) | Command::ShowTables { .. } => None,
        }
    }

    pub fn returns_rows(&self) -> bool {
        match self {
            Command::Query(_) | Command::ShowTables { .. } | Command::Describe(_) | Command::Explain { .. } => true,
            Command::Copy { to, .. } => !to.is_output(),
            Command::Views { .. } | Command::DropView(_) | Command::Table { .. } | Command::DropTable(_) | Command::Attach(_) | Command::Detach(_) => false,
        }
    }
}

/// What statements have made so far, for those after them. It's cheap to copy.
#[derive(Clone, Default)]
pub struct Names {
    /// By their names, in lowercase.
    views: HashMap<String, Arc<View>>,
    /// The names of the temporary tables, in lowercase.
    tables: HashSet<String>,
    /// The same for what was attached.
    attached: HashSet<String>,
    /// How many views there have been, also those that are gone by now.
    count: u64,
}

impl Names {
    /// Has to be called once a command is done. If it has failed, nothing changes.
    pub fn apply(&mut self, command: &Command) {
        match command {
            Command::Views { views, .. } => views.iter().for_each(|view| self.add(view.clone())),
            Command::DropView(name) => drop(self.views.remove(name)),
            Command::Table { name, .. } => drop(self.tables.insert(name.clone())),
            Command::DropTable(name) => drop(self.tables.remove(name)),
            Command::Attach(attach) => drop(self.attached.insert(attach.name.clone())),
            Command::Detach(name) => drop(self.attached.remove(name)),
            Command::Query(_) | Command::ShowTables { .. } | Command::Describe(_) | Command::Explain { .. } | Command::Copy { .. } => {}
        }
    }

    /// What a query can have in `FROM`, or before the name of a table.
    pub fn all(&self) -> impl Iterator<Item = &String> {
        self.views.values().map(|view| &view.name).chain(&self.tables).chain(&self.attached)
    }

    fn add(&mut self, view: Arc<View>) {
        self.count = self.count.max(view.number);
        self.views.insert(view.name.to_lowercase(), view);
    }
}

pub struct View {
    /// As it was written.
    name: String,
    /// No other view has the same.
    number: u64,
    query: ManuallyDrop<Box<ast::Query>>,
    /// See [`depth::most_nodes`].
    nodes: usize,
    /// The names of all tables and views that it uses, in lowercase.
    tables: Vec<String>,
    /// Names for its columns, if they get others.
    columns: Vec<Ident>,
    has_filters: bool,
    /// The name of the [`Init`], if it comes from there.
    file: Option<String>,
}

impl Drop for View {
    fn drop(&mut self) {
        // It can be gone long after the script, when there isn't a larger stack anymore.
        depth::while_parsing(self.nodes, || unsafe { ManuallyDrop::drop(&mut self.query) });
    }
}

/// Whether there may be a filter anywhere in a statement.
fn has_filters(tokens: &[TokenWithSpan]) -> bool {
    let words = ["where", "on", "using", "qualify", "having"];
    tokens.iter().any(|token| matches!(&token.token, Token::Word(word) if words.iter().any(|other| word.value.eq_ignore_ascii_case(other))))
}

/// What a script can have in it, and how its statements are read.
#[derive(Clone, Copy)]
pub struct ScriptOptions<'a> {
    /// The one of the session.
    pub zone: Zone,
    pub formats: Formats<'a>,
    /// Those in `FROM` that send a whole query to a source, in lowercase.
    pub functions: &'a [&'a str],
    /// Whether other scripts can come after this one. Then `CREATE TABLE` is the same as `CREATE TEMP TABLE`. Otherwise it's an error, because whoever writes it expects that the table stays.
    pub is_session: bool,
}

/// Everything in a script that something has to run for.
pub fn commands(sql: &str, names: &Names, options: ScriptOptions) -> Result<Vec<Entry>> {
    entries(sql, names, options, None)
}

/// The same for what comes before all others. Nobody checks its views before something uses them.
pub fn commands_of_init(Init { name, sql }: &Init, names: &Names, options: ScriptOptions) -> Result<Vec<Entry>> {
    entries(sql, names, options, Some(name)).map_err(|error| Error::InFile { name: name.clone(), error: Box::new(error) })
}

/// A check for each of these views, which were a single command. So those before the one with a mistake are fine.
pub fn one_by_one(views: &[Arc<View>], names: &Names, options: ScriptOptions) -> Result<Vec<Entry>> {
    let nodes = views.iter().chain(names.views.values()).map(|view| view.nodes).max().unwrap_or(0);
    depth::while_parsing(nodes, || {
        let mut script = Script::new(names, options, None);
        for view in views {
            script.names.add(view.clone());
            script.unchecked.push(view.name.to_lowercase());
            script.check_views()?;
        }
        Ok(script.entries)
    })
}

fn entries(sql: &str, names: &Names, options: ScriptOptions, file: Option<&String>) -> Result<Vec<Entry>> {
    let about_quotes = |error: Error| if let Error::Syntax(_) = error { file_names::without_quotes(sql, options.formats).unwrap_or(error) } else { error };
    let tokens = tokenized(sql).map_err(about_quotes)?;
    let statements: Vec<_> = tokens.split(|token| token.token == Token::SemiColon).collect();
    let nodes = statements.iter().map(|tokens| depth::most_nodes(tokens)).chain(names.views.values().map(|view| view.nodes)).max().unwrap_or(0);
    // Whatever goes through a syntax tree calls itself, also when it's copied or dropped. Only the ones that this returns can't be too deep, apart from views.
    depth::while_parsing(nodes, || {
        let mut script = Script::new(names, options, file);
        statements.into_iter().try_for_each(|tokens| script.add(tokens)).and_then(|()| script.check_views()).map_err(about_quotes)?;
        Ok(script.entries)
    })
}

struct Script<'a> {
    /// Those that are there after the last command, if nothing fails.
    names: Names,
    /// The names of the views since the last command. If one of them uses another one, a single command is enough for both. With hundreds of views where each one uses the
    /// one before, their statements would be very large otherwise.
    unchecked: Vec<String>,
    /// The views of an [`Init`] that the last statement uses.
    used: Vec<String>,
    entries: Vec<Entry>,
    /// The name of the [`Init`], if this is one.
    file: Option<&'a String>,
    options: ScriptOptions<'a>,
    /// The one of the last statement, see [`random`].
    seed: Cell<i64>,
}

impl<'a> Script<'a> {
    fn new(names: &Names, options: ScriptOptions<'a>, file: Option<&'a String>) -> Self {
        Script { names: names.clone(), unchecked: vec![], used: vec![], entries: vec![], file, options, seed: Cell::new(random::any_seed()) }
    }

    fn add(&mut self, tokens: &[TokenWithSpan]) -> Result<()> {
        self.add_statement(Tokens(tokens)).map_err(|error| attached::is_missing_semicolon(tokens, error))?;
        if self.file.is_some() && self.entries.iter().any(|entry| !matches!(entry.command, Command::Attach(_) | Command::Views { .. })) {
            return unsupported("anything but `ATTACH` and `CREATE VIEW` in a file that runs at the start");
        }
        Ok(())
    }

    fn push(&mut self, command: Command) -> Result<()> {
        let used = std::mem::take(&mut self.used);
        let views = self.roots(used).iter().map(|name| self.check(name, true)).collect::<Result<_>>()?;
        self.used.clear();
        self.names.apply(&command);
        self.entries.push(Entry { command, views, file: self.file.cloned() });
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
            if self.names.attached.contains(&attach.name) {
                return unsupported("`ATTACH` with the same name twice. `DETACH` makes room for another one");
            }
            return self.push(Command::Attach(attach));
        } else if tokens.take("detach") {
            return self.detach(tokens);
        } else if tokens.take("show") {
            return self.show(tokens);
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
            return unsupported(format!("a statement that {start}. There are queries, `CREATE VIEW`, `CREATE TEMP TABLE`, `DROP`, `ATTACH`, `DETACH`, `COPY ... TO`, `SHOW TABLES`, `DESCRIBE`, `SUMMARIZE` and `EXPLAIN`"));
        };
        self.push(command)
    }

    /// Everything after `COPY`.
    fn copy(&mut self, tokens: Tokens) -> Result<(Statement, CopyTo)> {
        let (query, file) = copy::split(tokens)?;
        Ok((self.statement(query)?, CopyTo::parse(file)?))
    }

    /// Adds the commands for the latest views.
    fn check_views(&mut self) -> Result<()> {
        let mut unchecked = std::mem::take(&mut self.unchecked);
        if self.file.is_some() {
            let views = unchecked.iter().map(|name| self.names.views[name].clone()).collect();
            self.entries.extend((!unchecked.is_empty()).then(|| Entry { command: Command::Views { views, check: None }, views: vec![], file: self.file.cloned() }));
            return Ok(());
        }
        for root in self.roots(unchecked.clone()) {
            let needed = self.needed(std::slice::from_ref(&root))?;
            let of_root: Vec<String> = unchecked.extract_if(.., |name| needed.contains(name)).collect();
            let is_known = |name: &String| *name == root || !of_root.contains(name) && self.names.views[name].file.is_none();
            let check = Some(self.check(&root, !needed.iter().all(is_known))?);
            let views = of_root.iter().map(|name| self.names.views[name].clone()).collect();
            self.entries.push(Entry { command: Command::Views { views, check }, views: vec![], file: None });
        }
        self.used.clear();
        Ok(())
    }

    /// Those of these views that no other one uses. A statement that checks them is enough for all.
    fn roots(&self, mut names: Vec<String>) -> Vec<String> {
        let used: HashSet<&String> = names.iter().flat_map(|name| self.names.views[name].tables.iter().filter(move |table| *table != name)).collect();
        let used: HashSet<String> = used.into_iter().cloned().collect();
        names.retain(|name| !used.contains(name));
        names
    }

    /// A statement that finds mistakes in a view. `with_others` says whether it can also find some in those that this one uses.
    fn check(&mut self, name: &str, with_others: bool) -> Result<ViewCheck> {
        let view = self.names.views[name].clone();
        let file = view.file.as_ref().map_or(String::new(), |file| format!(" of {file}"));
        let uses_others = with_others && view.tables.iter().any(|table| self.names.views.contains_key(table));
        let place = format!("the view `{}`{file}{}", view.name, if uses_others { " or one that it uses" } else { "" });
        Ok(ViewCheck { place, statement: self.statement(tokenized(&format!("FROM {}", Ident::with_quote('"', name)))?)? })
    }

    /// Everything after `CREATE`.
    fn create(&mut self, mut tokens: Tokens) -> Result<()> {
        let replaces = tokens.take("or") && tokens.expect("replace")?;
        let is_temporary = tokens.take("temporary") || tokens.take("temp");
        let is_table = tokens.take("table");
        if is_table && !is_temporary && !self.options.is_session {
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
        let (is_there, kind) = if is_table { (self.names.tables.contains(&key), "TEMP TABLE") } else { (self.names.views.contains_key(&key), "VIEW") };
        if if is_table { self.names.views.contains_key(&key) } else { self.names.tables.contains(&key) } {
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
            return self.push(Command::Table { name: key, columns: columns.into_iter().map(|name| name.value).collect(), statement });
        }
        let (has_filters, mut query) = (has_filters(tokens.0), with_attached(tokens.0.to_vec(), &self.names.attached, self.options.functions)?);
        // The others are about what had this name before.
        if is_there || self.unchecked.iter().any(|name| self.names.views[name].tables.contains(&key)) {
            self.check_views()?;
        }
        let tables = names_of_tables(&query);
        let number = self.names.count + 1;
        random::as_in_file(&mut query, number);
        let view = View { name: name.value, number, query: ManuallyDrop::new(query), nodes: depth::most_nodes(tokens.0), tables, columns, has_filters, file: self.file.cloned() };
        self.names.add(Arc::new(view));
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
        tokens.expect_end()?;
        self.check_views()?;
        let key = name.value.to_lowercase();
        match if is_table { self.names.tables.contains(&key) } else { self.names.views.contains_key(&key) } {
            true => self.push(if is_table { Command::DropTable(key) } else { Command::DropView(key) }),
            false if if_there => Ok(()),
            false => Err(if is_table { Error::UnknownTemporary(name.value) } else { Error::UnknownView(name.value) }),
        }
    }

    /// Everything after `DETACH`.
    fn detach(&mut self, mut tokens: Tokens) -> Result<()> {
        tokens.take("database");
        let if_there = tokens.take("if") && tokens.expect("exists")?;
        let name = tokens.name()?;
        tokens.expect_end()?;
        match self.names.attached.contains(&name.value.to_lowercase()) {
            true => self.push(Command::Detach(name.value.to_lowercase())),
            false if if_there => Ok(()),
            false => unsupported(format!("`DETACH` of `{name}`, because nothing was attached with that name")),
        }
    }

    /// Everything after `SHOW`.
    fn show(&mut self, mut tokens: Tokens) -> Result<()> {
        if !tokens.take("tables") {
            return unsupported("`SHOW` of anything but `TABLES`");
        }
        let of = if tokens.take("from") || tokens.take("in") { Some(tokens.name()?) } else { None };
        tokens.expect_end()?;
        if let Some(name) = of.as_ref().filter(|name| !self.names.attached.contains(&name.value.to_lowercase())) {
            return unsupported(format!("`SHOW TABLES` of `{name}`, because nothing was attached with that name"));
        }
        let mut views: Vec<String> = self.names.views.values().map(|view| view.name.clone()).collect();
        views.sort();
        self.push(Command::ShowTables { views, of: of.map(|name| name.value.to_lowercase()) })
    }

    /// A query with all views that it needs.
    fn statement(&mut self, tokens: Vec<TokenWithSpan>) -> Result<Statement> {
        let mut has_filters = has_filters(&tokens);
        let mut query = with_attached(tokens, &self.names.attached, self.options.functions)?;
        let needed = self.needed(&names_of_tables(&query))?;
        let views = &self.names.views;
        self.used = needed.iter().filter(|name| views[*name].file.is_some()).cloned().collect();
        if !needed.is_empty() {
            let mut with = parsed("WITH a AS (SELECT 1) SELECT 1").with.expect("it's there");
            let named = with.cte_tables.pop().expect("there's one");
            let mut add = |name: &str, of: &str, query: ast::Query| {
                let View { columns, has_filters: own, .. } = &*views[of];
                has_filters |= own;
                let mut named = named.clone();
                named.alias.name = Ident::with_quote('"', name);
                named.alias.columns = columns.iter().map(|name| ast::TableAliasColumnDef { name: name.clone(), data_type: None }).collect();
                *named.query = query;
                with.cte_tables.push(named);
            };
            let mut copies = random::Copies::new(needed.iter().map(|name| (&name[..], &**views[name].query, &views[name].tables[..])));
            for name in &needed {
                let mut query = (**views[name].query).clone();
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
        let statement = Statement::of(query, self.options.zone, self.options.formats, self.seed.get(), has_filters)?;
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
                Some(name) if let Some(view) = self.names.views.get(name).filter(|_| !needed.contains(name)) => {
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

/// A name of a table as a query has to write it: in quotes if something else than letters is in it, or if it's also a word of SQL. The name of a view is the same in any case, and then `in_any_case` is true.
pub fn as_written(name: &str, in_any_case: bool) -> String {
    let is_simple = match tokenized(name).as_deref() {
        Ok([TokenWithSpan { token: Token::Word(word), .. }]) if word.quote_style.is_none() && (in_any_case || name.to_lowercase() == name) => {
            word.keyword == Keyword::NoKeyword || with_attached(tokenized(&format!("FROM {name}")).expect("it's a word"), &HashSet::new(), &[]).is_ok_and(|query| TableNames::of(&query) == [name])
        }
        _ => false,
    };
    if is_simple { name.into() } else { Ident::with_quote('"', name).to_string() }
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

    fn expect_end(&mut self) -> Result<()> {
        if self.peek().is_some() { self.unexpected("the end of the statement") } else { Ok(()) }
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
