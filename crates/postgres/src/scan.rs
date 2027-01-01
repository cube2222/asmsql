//! Reads tables: which connections there are, what each of them asks for, and what comes back.
//!
//! All connections see the same data, because they take over the snapshot of the first one. A table is read in ranges of pages, and each of them is a query of its own. So a `LIMIT` stops early, and several connections
//! can share a table without agreeing on anything before.

use crate::{
    Canceller, Column, Connection, Error, Event, Query, Result, Rows, Server, Table, Transaction,
    catalog::{Name, Pages, Questions, Relation, questions_about, relation_of, relations},
    conditions::Filter,
    groups::ExpectedGroups,
    kernels::{Field, Shape},
    types::{Reading, quoted},
};
use futures_util::FutureExt;
use std::{
    collections::VecDeque,
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering::Relaxed}},
    task::Poll,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::oneshot, time::{timeout, timeout_at}};

/// Only reading, and always the same data.
const BEGIN: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// Whatever is shown as text looks the same for everybody. And if we're gone without saying so, the server notices it while it calculates something. It only knows that since version 14, so it isn't an error if it
/// can't.
const SETTINGS: &str = "SELECT set_config(name, CASE name WHEN 'TimeZone' THEN 'UTC' WHEN 'DateStyle' THEN 'ISO' WHEN 'client_connection_check_interval' THEN '10s' ELSE 'postgres' END, true)
FROM pg_catalog.pg_settings WHERE name IN ('TimeZone', 'DateStyle', 'IntervalStyle', 'client_connection_check_interval')";

/// For all connections but the first one. If somebody wants to change a table that we're reading, they wait for us, and everybody who comes later waits for them. So another connection of ours would wait for
/// itself, and the server can't know that. The first one never has to wait for a table that it's reading already.
const DONT_WAIT: &str = "SET LOCAL lock_timeout = '1s'";

const EXPORT: &str = "SELECT pg_catalog.pg_export_snapshot()";

/// Stopping a query is an error for the server, and after one, a transaction can only end. But others need the snapshot for as long as the transaction is there. So everything happens after this, and
/// [`GO_BACK`] forgets the error.
const REMEMBER: &str = "SAVEPOINT before";
const GO_BACK: &str = "ROLLBACK TO SAVEPOINT before";

/// How many connections there are at most, unless somebody says something else. With eight cores in the server, more hardly help.
pub const CONNECTIONS: usize = 4;

/// A connection should have about so many pages to read, or it isn't worth opening it.
pub(crate) const PAGES_PER_CONNECTION: u64 = 1000;

/// The first range of a scan if that may be enough. It's less than a millisecond of work.
const FIRST_PAGES: u64 = 100;

/// If ranges have got as large as this, the first rows weren't enough. If all of a table is needed, they start with that.
const MANY_PAGES: u64 = 10 * FIRST_PAGES;

/// How long the server should work on a range. The time for understanding the query makes no difference then, and new conditions are still used soon.
const TIME: Duration = Duration::from_millis(100);

/// If a few rows take this many times as long as groups, nobody has to look at more of them.
const FAR_SLOWER: f64 = 2.0;
/// Rows only come from now on if a page takes less than this part of the time that it takes as groups. They're more work for everybody else, and measurements of a few ranges
/// can be off by 10 to 20%.
const CLEARLY_FASTER: f64 = 0.85;

/// How many rows a range needs to have before anybody says that it had too many groups.
const ROWS_FOR_JUDGING: f64 = 10_000.0;

/// How many groups there can be at all.
pub(crate) const MOST_NUMBERS: u64 = u32::MAX as u64;

/// The largest part of the rows for which an index is used.
pub(crate) const MOST_BY_INDEX: f64 = 0.05;

/// If no more than this is enough, a single query is faster than several connections.
const FEW_ROWS: usize = 100_000;

/// What the server says after [`DONT_WAIT`].
const LOCKED: &str = "55P03";

/// How long to wait for a server that has to stop. What's on its way still has to be read. This only happens next to something else, and whoever waits for it at the end can have a limit of their own.
const PATIENCE: Duration = Duration::from_secs(30);

/// How often to look whether another scan has left a connection, while one that's being opened takes too long.
const LOOK_AGAIN: Duration = Duration::from_millis(20);

/// What a server knew at one moment. As long as this is there, all of its tables can be read as they were then, any number of times.
pub struct Snapshot {
    server: Arc<Server>,
    /// What others need to see the same.
    name: String,
    /// Connections that nobody uses right now.
    idle: Mutex<Vec<Open>>,
    /// How many there are, with those that are used.
    count: Arc<AtomicUsize>,
    /// How many there can be. That's fewer than somebody wants if the server doesn't have so many for us.
    most: AtomicUsize,
    is_utf8: bool,
    /// What everything runs on, for starting something from anywhere.
    runtime: Handle,
}

/// A connection that sees the snapshot. It counts until it's gone.
struct Open {
    connection: Connection,
    /// Whether it's the one that others have the snapshot from.
    is_first: bool,
    _counted: Counted,
}

struct Counted(Arc<AtomicUsize>);

impl Counted {
    fn new(count: &Arc<AtomicUsize>) -> Counted {
        count.fetch_add(1, Relaxed);
        Counted(count.clone())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

impl Snapshot {
    /// Connects, and finds out everything about some tables. With a server that's known already, all of that only takes the round trips for connecting.
    pub async fn open(server: Arc<Server>, names: &[Name], most_connections: usize) -> Result<(Arc<Snapshot>, Vec<Relation>)> {
        let questions = Questions::new(names);
        let parameters = questions.parameters();
        let first = [BEGIN, SETTINGS, EXPORT, REMEMBER].map(|sql| Query::new(sql).as_text());
        let count = Arc::default();
        let counted = Counted::new(&count);
        let queries = [&first[..], &questions.queries(&parameters)].concat();
        let (connection, results) = loop {
            let mut connection = server.connect(&queries).await?;
            // Thousands of columns with their statistics have a few MB.
            let results = connection.tables(256 << 20).await;
            // Somebody may have ended it since the last statement. There are only a few of those, and then it's a new one.
            if results.is_ok() || !connection.is_used || !connection.is_over() {
                break (connection, results);
            }
        };
        let (name, relations) = match results.and_then(|results| Snapshot::known(names, &results)) {
            Ok(known) => known,
            Err(error) => {
                server.take_back(connection, &Handle::current());
                return Err(error);
            }
        };
        let is_utf8 = connection.session().parameters.get("server_encoding").is_some_and(|encoding| encoding == "UTF8");
        let idle = Mutex::new(vec![Open { connection, is_first: true, _counted: counted }]);
        Ok((Arc::new(Snapshot { server, name, idle, count, most: AtomicUsize::new(most_connections.max(1)), is_utf8, runtime: Handle::current() }), relations))
    }

    /// Its name, and the tables, from the answers to the first queries.
    fn known(names: &[Name], results: &[Table]) -> Result<(String, Vec<Relation>)> {
        let [_, _, exported, _, about @ ..] = results else { return Err(Error::Broken("some answers are missing".into())) };
        let name = exported.rows.first().and_then(|row| row.first()?.clone()).and_then(|name| String::from_utf8(name).ok()).ok_or(Error::Broken("the snapshot has no name".into()))?;
        Ok((name, relations(names, about)?))
    }

    /// Whether the server has its texts in UTF-8.
    pub fn is_utf8(&self) -> bool {
        self.is_utf8
    }

    /// Asks some small questions about plans, whose answers come as text. For all of them, that's one round trip. If other scans have all connections right now, nobody waits for that, and there's nothing.
    ///
    /// Whoever drops this doesn't stop it, because others need the connection.
    async fn ask(self: &Arc<Self>, plans: &[&Plan], question: impl Fn(String) -> String) -> Result<Vec<Table>> {
        let sql: Vec<String> = plans.iter().map(|plan| question(plan.sql(Range::ALL))).collect();
        let parameters: Vec<_> = plans.iter().map(|plan| plan.filter.parameters()).collect();
        self.answers(&sql.iter().zip(&parameters).map(|(sql, parameters)| Query { parameters, ..Query::new(sql).as_text() }).collect::<Vec<_>>()).await
    }

    async fn answers(self: &Arc<Self>, queries: &[Query<'_>]) -> Result<Vec<Table>> {
        let Some(mut open) = self.idle() else { return Ok(vec![]) };
        // After an error, a transaction can only end, and it's the one that all others need.
        open.connection.send(queries)?;
        open.connection.send(&[Query::new(GO_BACK)])?;
        let (snapshot, (sender, answer)) = (self.clone(), oneshot::channel());
        self.server.start(&self.runtime, async move {
            let results = open.connection.tables(16 << 20).await;
            let is_back = open.connection.tables(1 << 20).await.is_ok();
            if is_back {
                snapshot.idle.lock().unwrap().push(open);
            }
            _ = sender.send(results);
        });
        answer.await.map_err(|_| Error::Broken("nobody has read its answer".into()))?
    }

    /// Finds out what a query returns that somebody has written. It becomes a relation, whose columns have these names for everybody else.
    pub async fn relation_of(self: &Arc<Self>, text: &str) -> Result<(Relation, Vec<String>)> {
        let sql = questions_about(text);
        let answers = self.answers(&sql.each_ref().map(|sql| Query::new(sql).as_text())).await.map_err(|error| match error {
            // It can't stand in parentheses, or it's several ones.
            Error::Server(error) if matches!(&error.code[..], "42601" | "0A000") => {
                Error::Table(format!("{error}\nOnly a single query is possible that could also be a part of another one: `SELECT`, `WITH`, `VALUES` or `TABLE`"))
            }
            error => error,
        })?;
        let [of_columns, plan] = &answers[..] else { return Err(Error::Broken("it hasn't said which columns a query has".into())) };
        Ok(relation_of(text, &of_columns.columns, Expected::of(plan).map(|expected| expected.rows)))
    }

    /// What the server expects of some plans, or nothing if it [couldn't be asked](Self::ask).
    pub async fn explain(self: &Arc<Self>, plans: &[&Plan]) -> Result<Vec<Expected>> {
        let results = self.ask(plans, |sql| format!("EXPLAIN {sql}")).await?;
        results.iter().map(|result| Expected::of(result).ok_or(Error::Broken("its plan for a query has another form".into()))).collect()
    }

    /// How many rows a plan really has, if it could be asked.
    pub async fn count(self: &Arc<Self>, plan: &Plan) -> Result<Option<u64>> {
        let results = self.ask(&[plan], |sql| format!("SELECT count(*) FROM ({sql}) AS s")).await?;
        let Some(result) = results.first() else { return Ok(None) };
        let count = result.rows.first().and_then(|row| str::from_utf8(row.first()?.as_ref()?).ok()?.parse().ok());
        count.map(Some).ok_or(Error::Broken("it hasn't counted what it was asked for".into()))
    }

    /// How many connections there are.
    pub fn connections(&self) -> usize {
        self.count.load(Relaxed)
    }

    /// Opens a connection that sees the same data, and already asks for something.
    async fn open_another(&self, plan: &Plan, range: Range, counted: Counted) -> Result<Open> {
        // It's only made of letters and digits, but who knows what a server sends.
        let import = format!("SET TRANSACTION SNAPSHOT '{}'", self.name.replace('\'', "''"));
        let mut connection = self.server.connect(&[BEGIN, &import, SETTINGS, DONT_WAIT, REMEMBER].map(|sql| Query::new(sql).as_text())).await?;
        plan.ask(&mut connection, range)?;
        connection.tables(1 << 20).await?;
        Ok(Open { connection, is_first: false, _counted: counted })
    }

    /// One that nobody uses. If the first one is free, it's that, so that it's usually the one that has a table open.
    fn idle(&self) -> Option<Open> {
        let mut idle = self.idle.lock().unwrap();
        let first = idle.iter().position(|open| open.is_first);
        first.map(|first| idle.swap_remove(first)).or_else(|| idle.pop())
    }
}

/// Nobody needs it anymore, so its transactions end, and the server can clean up old rows again. The next statement can go on with the connections.
impl Drop for Snapshot {
    fn drop(&mut self) {
        for Open { connection, .. } in std::mem::take(&mut *self.idle.lock().unwrap()) {
            self.server.take_back(connection, &self.runtime);
        }
    }
}

/// How a server would run a query, by its own estimate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Expected {
    pub rows: f64,
    /// How many it has to look at for that. An index can find far more than what other conditions leave.
    pub found: f64,
    /// Whether it finds them with an index, and never goes through a whole table.
    pub uses_index: bool,
    /// What it would cost, where reading the next page of a table is 1.
    pub cost: f64,
}

impl Expected {
    /// What `EXPLAIN` has returned.
    fn of(result: &Table) -> Option<Expected> {
        Expected::new(&result.rows.iter().filter_map(|row| Some(String::from_utf8_lossy(row.first()?.as_ref()?).into_owned())).collect::<Vec<_>>())
    }

    /// Such as `Index Scan using t_pkey on t  (cost=0.29..8.31 rows=1 width=10)`, with more lines for what's below that.
    fn new(lines: &[String]) -> Option<Expected> {
        let rows_of = |line: &String| line.split_once(" rows=")?.1.split(' ').next()?.parse::<f64>().ok();
        let rows = rows_of(lines.first()?)?;
        let cost = lines.first()?.split_once("..")?.1.split(' ').next()?.parse().ok()?;
        let found = lines.iter().filter_map(rows_of).fold(rows, f64::max);
        let has = |text: &str| lines.iter().any(|line| line.contains(text));
        Some(Expected { rows, found, uses_index: (has("Index Scan") || has("Index Only Scan")) && !has("Seq Scan"), cost })
    }

    /// Whether a [single query](Plan::use_index) with an index is better than going through all pages. With more rows, both take about as long, and several connections can only share the second way.
    pub fn is_for_index(&self, relation: &Relation) -> bool {
        self.uses_index && relation.estimated_rows.is_none_or(|all| self.found <= all * MOST_BY_INDEX)
    }
}

/// Which columns of a table are read, and how.
#[derive(Clone, Debug)]
pub struct Plan {
    /// What's asked for, and from which table.
    list: String,
    table: String,
    /// If it's about [groups](crate::groups::Grouped).
    groups: Option<Groups>,
    pub filter: Filter,
    /// If each query gets another filter, with some of the keys that are needed. Then there are no ranges of pages.
    parts: Vec<Filter>,
    /// If any rows do, how many are enough. Each range returns at most as many.
    enough: Option<usize>,
    /// If only so many of the first rows in some order are needed, of each range. It starts with `ORDER BY`.
    first: Option<(String, usize)>,
    /// Only the rows of so many percent of the pages, from everywhere in the table.
    sample: Option<f64>,
    /// Whether the first rows can be enough. Then the next range is only asked for if somebody wants it, so that there's usually nothing to cancel.
    pub can_end_early: bool,
    /// What comes back, in that order.
    pub shape: Shape,
    /// For each column that somebody wants: its place in there, and what else has to be known.
    pub columns: Vec<PlannedColumn>,
    pages: Option<Pages>,
    /// How many rows there can be for each page number, in all partitions together.
    rows_per_page: u64,
    /// It's an error if there are more groups than this, because the engine can't add up more numbers with 128 bits. It's an option for tests.
    pub most_groups: u64,
    /// How many pages a table needs to have before both groups and rows are tried. An option as well.
    pub least_for_trial: u64,
}

#[derive(Clone, Debug)]
struct Groups {
    /// What they go by, with commas in between.
    keys: String,
    /// What's asked for if each row should come as a group of its own.
    rows: String,
    /// About how many rows a page has, and how many groups there are, if that's known.
    rows_per_page: f64,
    expected: Option<ExpectedGroups>,
    /// Whether rows come instead in any case.
    only_rows: bool,
    /// Whether rows can come instead, if there are too many groups.
    can_be_rows: bool,
}

/// Something that the server is asked for.
#[derive(Clone)]
pub(crate) struct Output {
    /// For errors.
    pub name: String,
    pub sql: String,
    /// The same as if a row was a group of its own.
    pub row: String,
    pub reading: Reading,
    pub is_nullable: bool,
    /// If it's a sum or a count, the smallest and the largest number that each row can add.
    pub of_values: Option<[i64; 2]>,
}

#[derive(Clone, Debug)]
pub struct PlannedColumn {
    pub name: String,
    pub place: usize,
    pub reading: Reading,
}

impl Plan {
    /// For some columns of a table, by their numbers, each with how it's read.
    ///
    /// The server sends them in another order: first those that always have the same size, and can't be null. For these, the kernel knows before where they are in each row.
    ///
    /// Only rows that match the filter are needed. Without one, any `enough` of them can be.
    pub fn new(relation: &Relation, wanted: &[(usize, Reading)], filter: Filter, enough: Option<usize>) -> Plan {
        let outputs = wanted.iter().map(|(number, reading)| {
            let column = &relation.columns[*number];
            let sql = quoted(&column.name) + reading.cast;
            Output { name: column.name.clone(), row: sql.clone(), sql, reading: reading.clone(), is_nullable: !column.is_never_null, of_values: None }
        });
        let enough = enough.filter(|_| filter.is_empty());
        Plan::of(relation, outputs.collect(), None, filter, enough)
    }

    /// For groups by these keys, and about how many there are. If there turn out to be too many, rows come instead, unless the table could have more than 2^32 of them.
    pub(crate) fn of_groups(relation: &Relation, outputs: Vec<Output>, keys: Vec<String>, expected: Option<ExpectedGroups>, filter: Filter) -> Plan {
        Plan::of(relation, outputs, Some((keys, expected)), filter, None)
    }

    fn of(relation: &Relation, outputs: Vec<Output>, keys: Option<(Vec<String>, Option<ExpectedGroups>)>, filter: Filter, enough: Option<usize>) -> Plan {
        let mut order: Vec<usize> = (0..outputs.len()).collect();
        order.sort_by_key(|number| (outputs[*number].reading.sent.kind().sent().is_none(), outputs[*number].is_nullable));
        let list = |of: fn(&Output) -> &String| order.iter().map(|number| of(&outputs[*number]).clone()).collect::<Vec<_>>().join(", ");
        let (list, rows) = (list(|output| &output.sql), list(|output| &output.row));
        let shape = Shape { fields: order.iter().map(|number| outputs[*number].reading.field(outputs[*number].is_nullable)).collect::<Vec<Field>>() };
        let columns = outputs.iter().enumerate().map(|(number, Output { name, reading, .. })| {
            let place = order.iter().position(|other| *other == number).expect("all of them are in there");
            PlannedColumn { name: name.clone(), place, reading: reading.clone() }
        });
        let groups = keys.map(|(keys, expected)| Groups {
            rows,
            rows_per_page: relation.estimated_rows.zip(relation.pages).map_or(0.0, |(rows, pages)| rows / pages.all.max(1) as f64),
            expected,
            only_rows: false,
            can_be_rows: relation.pages.is_some_and(|pages| pages.all.saturating_mul(pages.rows) <= MOST_NUMBERS),
            keys: keys.join(", "),
        });
        // The server chooses between an index and all pages, and in a small table, neither takes long.
        let is_short = enough.is_some_and(|enough| enough <= FEW_ROWS);
        let pages = relation.pages.filter(|pages| !is_short && (filter.is_empty() || pages.all > PAGES_PER_CONNECTION));
        let rows_per_page = pages.map_or(1, |pages| pages.rows * pages.all.div_ceil(pages.most.max(1)).max(1));
        let table = relation.from.clone().unwrap_or_else(|| format!("{}.{}", quoted(&relation.schema), quoted(&relation.name)));
        Plan { list, table, groups, filter, parts: vec![], enough, first: None, sample: None, can_end_early: false, shape, columns: columns.collect(), pages, rows_per_page, most_groups: MOST_NUMBERS, least_for_trial: 10 * MANY_PAGES }
    }

    fn sql(&self, range: Range) -> String {
        let mut conditions = match range {
            Range { is_all: true, .. } => vec![],
            // Whatever comes after the last page that we know about isn't left out, although nobody should see anything there.
            Range { first, end: None, .. } => vec![format!("ctid >= '({first},0)'")],
            Range { first, end: Some(end), .. } => vec![format!("ctid >= '({first},0)'"), format!("ctid < '({end},0)'")],
        };
        conditions.extend_from_slice(self.filter_of(range).conditions());
        let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
        let limit = match &self.first {
            Some((order, rows)) => format!(" {order} LIMIT {rows}"),
            None => self.enough.map_or(String::new(), |enough| format!(" LIMIT {enough}")),
        };
        let (list, groups) = match &self.groups {
            Some(Groups { rows, .. }) if range.as_rows => (rows, String::new()),
            Some(Groups { keys, .. }) if !keys.is_empty() => (&self.list, format!(" GROUP BY {keys}")),
            _ => (&self.list, String::new()),
        };
        // With the same number, it's the same pages every time.
        let sample = self.sample.map_or(String::new(), |percent| format!(" TABLESAMPLE SYSTEM ({percent}) REPEATABLE (1)"));
        // Otherwise, the server puts all columns that are needed together for each row, and only sorts them after that, which takes nearly twice as long. In partitions, several rows can have the same place,
        // but a few more rows don't matter.
        if self.first.is_some() && self.has_ranges() {
            return format!("SELECT {list} FROM {table} WHERE ctid = ANY (ARRAY(SELECT ctid FROM {table}{filter}{limit}))", table = self.table);
        }
        format!("SELECT {list} FROM {}{sample}{filter}{groups}{limit}", self.table)
    }

    /// What the server is asked for, without the pages of each range. Constants aren't in there.
    pub fn description(&self) -> String {
        self.sql(Range::ALL)
    }

    /// Whether it's read in ranges of pages, and not with a single query.
    pub fn has_ranges(&self) -> bool {
        self.pages.is_some()
    }

    /// Reads only about so many pages, from everywhere in the table. There's no filter then, because whoever wants that finds out how many rows pass it.
    pub fn sample(relation: &Relation, wanted: &[(usize, Reading)], pages: u64) -> Option<Plan> {
        let all = relation.pages?.all.max(1);
        let sample = Some((100.0 * pages as f64 / all as f64).min(100.0));
        Some(Plan { sample, pages: None, ..Plan::new(relation, wanted, Filter::default(), None) })
    }

    /// Reads a column with decimals [as large ones](Reading::into_large). For sums, that's the only way in which all of them fit.
    pub fn make_large(&mut self, column: usize) {
        let PlannedColumn { place, reading, .. } = &mut self.columns[column];
        *reading = reading.clone().into_large();
        self.shape.fields[*place].kind = reading.sent.kind();
    }

    /// Every row comes as a group of its own.
    pub fn without_groups(&mut self) {
        if let Some(groups) = &mut self.groups {
            groups.only_rows = true;
        }
    }

    /// Whether groups hardly save anything, going by the estimates. It costs the server several times as much then to make them, and they still have to be sent.
    fn has_too_many_groups(&self) -> bool {
        let (Some(Groups { can_be_rows: true, expected, only_rows, .. }), Some(_)) = (&self.groups, self.pages) else { return false };
        *only_rows || expected.is_some_and(|expected| expected.are_too_many())
    }

    /// Whether it's worth it to find out if rows come faster than groups.
    fn could_be_faster_as_rows(&self) -> bool {
        matches!((&self.groups, self.pages), (Some(Groups { can_be_rows: true, .. }), Some(pages)) if pages.all >= self.least_for_trial)
    }

    /// The same once a range with groups is finished. In a small one, there can be many although larger ones don't have more.
    fn returned_too_many_groups(&self, range: Range, groups: u64) -> bool {
        let (Some(Groups { rows_per_page, can_be_rows: true, expected, .. }), Some(end), Some(pages), false) = (&self.groups, range.end, self.pages, range.as_rows) else { return false };
        let rows = (end - range.first) as f64 * rows_per_page;
        let expected = expected.unwrap_or_else(|| ExpectedGroups::unknown(pages.all as f64 * rows_per_page));
        rows > ROWS_FOR_JUDGING && expected.corrected(rows, groups as f64).are_too_many()
    }

    /// Asks a connection for a range.
    fn ask(&self, connection: &mut Connection, range: Range) -> Result<()> {
        connection.send(&[Query { parameters: &self.filter_of(range).parameters(), ..Query::new(&self.sql(range)) }])
    }

    /// With an index, and few rows, everything is a single query. The server has said that it would do that.
    pub fn use_index(&mut self) {
        self.pages = None;
    }

    /// The same for a lot of keys, where each query gets some of them. All of these filters together are the one of the plan.
    pub fn use_index_for_parts(&mut self, parts: Vec<Filter>) {
        (self.pages, self.rows_per_page, self.parts) = (None, 1, parts);
    }

    /// Only so many of the first rows are needed.
    pub fn only_first(&mut self, order: String, rows: usize) {
        self.first = Some((order, rows));
    }

    /// The first rows, if an index has those where a column is null in another place than they're needed. So these rows get a query of their own, and the second one only runs if the first one
    /// hasn't returned enough.
    pub fn one_after_the_other(&mut self, parts: [Filter; 2]) {
        self.use_index_for_parts(parts.into());
    }

    fn filter_of(&self, range: Range) -> &Filter {
        self.parts.get(range.part).unwrap_or(&self.filter)
    }

    /// How many connections it's worth.
    fn connections(&self) -> usize {
        let of_pages = self.pages.map_or(0, |pages| pages.all / PAGES_PER_CONNECTION) as usize;
        of_pages.max(self.parts.len()).max(1)
    }

    /// Whether the server really sends what was planned. Somebody could have changed the table since then.
    fn check(&self, columns: &[Column]) -> Result<()> {
        let mut from = vec![(0, 0); self.columns.len()];
        self.columns.iter().for_each(|column| from[column.place] = column.reading.from);
        // For all other types, it makes no difference for reading them.
        let digits = |(ty, modifier): (u32, i32)| if matches!(ty, 1700 | 1231) { modifier } else { -1 };
        if columns.iter().map(|column| (column.ty, digits((column.ty, column.modifier)))).ne(from.into_iter().map(|from| (from.0, digits(from)))) {
            return Err(Error::Table("somebody has changed the columns of a table in PostgreSQL while we read it".into()));
        }
        Ok(())
    }
}

/// Some pages of a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range {
    first: u64,
    /// `None` for the last one, which has everything after its first page.
    end: Option<u64>,
    /// It's the only one, and has no condition at all.
    is_all: bool,
    /// Whether each row should come as a group of its own.
    as_rows: bool,
    /// Which [part](Plan::use_index_for_parts) of the keys it's about.
    part: usize,
}

impl Range {
    const ALL: Range = Range { first: 0, end: None, is_all: true, as_rows: false, part: 0 };

    /// Rows of different parts have different numbers, as long as none of them has a billion.
    fn of_part(part: usize) -> Range {
        Range { first: (part as u64) << 30, part, ..Range::ALL }
    }
}

/// Finds out whether a range takes less time if its rows come, or if the server makes groups of them. The server hardly saves any work with groups, so it depends on the network: with a slow one, rows can take
/// nine times as long, and on the same machine, they're often faster. An address doesn't say that, because there can be a tunnel behind it.
///
/// So while the first groups are made, a few pages come as rows. If these don't take far longer, all connections get some more at about the same time, because they also share the network. Then it's decided.
#[derive(Clone, Copy, Debug)]
struct Trial {
    /// How many ranges of rows come after the first one: one for each connection.
    more: usize,
    /// How many ranges of rows were asked for, and how many have come.
    asked: usize,
    finished: usize,
    /// How long a page took in the first one, and in all others together, in seconds.
    first: Option<f64>,
    others: f64,
    /// The same for the fastest one with groups. Later ones take longer, because they run next to the first rows.
    groups: Option<f64>,
}

impl Trial {
    fn new(connections: u64) -> Trial {
        Trial { more: connections as usize, asked: 0, finished: 0, first: None, others: 0.0, groups: None }
    }

    /// How many pages should come as rows next, if any.
    fn next_rows(&mut self) -> Option<u64> {
        let pages = match (self.asked, self.first, self.groups) {
            (0, ..) => FIRST_PAGES,
            (asked, Some(_), Some(_)) if asked <= self.more => 5 * FIRST_PAGES,
            _ => return None,
        };
        self.asked += 1;
        Some(pages)
    }

    /// A range is finished. Returns whether rows should come from now on, once that's known.
    fn finished(&mut self, as_rows: bool, time_per_page: f64) -> Option<bool> {
        match (as_rows, self.first) {
            (false, _) => self.groups = Some(self.groups.map_or(time_per_page, |fastest| fastest.min(time_per_page))),
            (true, None) => self.first = Some(time_per_page),
            (true, Some(_)) => (self.others, self.finished) = (self.others + time_per_page, self.finished + 1),
        }
        let (first, groups) = (self.first?, self.groups?);
        if self.finished == self.more {
            return Some(self.others / (self.more as f64) < CLEARLY_FASTER * groups);
        }
        (first > FAR_SLOWER * groups).then_some(false)
    }

    /// For the record: how long a page takes in both ways, in microseconds.
    fn times(&self) -> [f64; 2] {
        let rows = if self.finished == self.more { self.others / self.more as f64 } else { self.first.unwrap_or(0.0) };
        [self.groups.unwrap_or(0.0), rows].map(|time| 1e6 * time)
    }
}

/// Decides which range comes next.
struct Ranges {
    pages: Option<Pages>,
    /// If it's about parts of the keys instead, how many these are.
    parts: usize,
    next: u64,
    /// How many pages it gets.
    size: u64,
    is_done: bool,
    connections: u64,
    /// Some that nobody could read so far.
    returned: Vec<Range>,
    /// From now on, rows should come instead of groups.
    as_rows: bool,
    /// As long as it isn't known what's faster.
    trial: Option<Trial>,
    /// What came out of it, for the record.
    note: Option<String>,
}

impl Ranges {
    fn new(pages: Option<Pages>, parts: usize, connections: u64, size: u64) -> Ranges {
        Ranges { pages, parts, next: 0, size, is_done: false, connections, returned: vec![], as_rows: false, trial: None, note: None }
    }

    /// Takes the next one.
    fn next(&mut self) -> Option<Range> {
        if self.is_done || !self.returned.is_empty() {
            return self.returned.pop();
        }
        let first = self.next;
        if self.parts > 0 {
            self.next += 1;
            self.is_done = self.next == self.parts as u64;
            return Some(Range::of_part(first as usize));
        }
        let Some(Pages { most, .. }) = self.pages else {
            self.is_done = true;
            return Some(Range { as_rows: self.as_rows, ..Range::ALL });
        };
        let pages_of_rows = self.trial.as_mut().and_then(Trial::next_rows);
        // At the end, all connections should be busy for about as long.
        let size = pages_of_rows.unwrap_or(self.size).min((most.saturating_sub(first) / (2 * self.connections)).max(FIRST_PAGES));
        self.next = first + size;
        self.is_done = self.next >= most;
        Some(Range { first, end: (!self.is_done).then_some(self.next), is_all: first == 0 && self.is_done, as_rows: self.as_rows || pages_of_rows.is_some(), part: 0 })
    }

    /// A range is finished, and took this long. The next ones should take about [`TIME`].
    fn finished(&mut self, range: Range, time: Duration) {
        let Some(end) = range.end else { return };
        if let Some(trial) = &mut self.trial {
            let Some(as_rows) = trial.finished(range.as_rows, time.as_secs_f64() / (end - range.first) as f64) else { return };
            let [groups, rows] = trial.times();
            self.note = Some(format!("a page takes {groups:.1} µs as groups and {rows:.1} µs as rows, so {} come from now on", if as_rows { "rows" } else { "groups" }));
            (self.as_rows, self.trial) = (self.as_rows || as_rows, None);
        }
        let size = ((end - range.first) as f64 * TIME.as_secs_f64() / time.as_secs_f64().max(1e-4)) as u64;
        self.size = size.clamp(FIRST_PAGES.max(self.size / 2), 4 * self.size);
    }
}

/// Some rows of a table, for one thread.
pub struct Part {
    pub rows: Rows,
    /// The number of the first one. No other row of the table has the same, and in the order of the table, later ones have larger ones.
    pub first: u64,
}

/// Reads a table. It only reads from the network while somebody waits for the next part.
pub struct Scan {
    snapshot: Arc<Snapshot>,
    plan: Arc<Plan>,
    ranges: Ranges,
    running: Vec<Running>,
    /// How many connections it should have.
    most: usize,
    stage: Stage,
    /// How many rows have come.
    rows: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    New,
    /// With a single connection. If the first rows may be enough, others would only cost time.
    First,
    /// The first rows are gone. If somebody wants more, the others are opened.
    Next,
    All,
}

/// A connection that somebody waits for.
struct Running {
    state: State,
    next: Pin<Box<dyn Future<Output = Happened> + Send>>,
}

enum State {
    /// It's being opened, and has asked for this range already. By then, it should be there.
    Opening(Range, Instant),
    Reading(Canceller),
}

enum Happened {
    Event(Busy, Result<Event>),
    Opened(Range, Result<Open>),
}

/// A connection that reads the table.
struct Busy {
    open: Open,
    /// Its ranges. The first one is read right now, and the next one is already on its way to the server.
    ranges: VecDeque<Range>,
    /// How many rows of the first one are already here.
    rows: u64,
    started: Instant,
}

impl Scan {
    pub fn new(snapshot: Arc<Snapshot>, plan: Arc<Plan>) -> Scan {
        // There's nothing to ask if no row matches.
        let stage = if plan.filter.is_never { Stage::All } else { Stage::New };
        let most = plan.connections().min(snapshot.most.load(Relaxed));
        let mut ranges = Ranges::new(plan.pages, plan.parts.len(), most as u64, if plan.can_end_early { FIRST_PAGES } else { MANY_PAGES });
        ranges.as_rows = plan.has_too_many_groups();
        ranges.trial = plan.could_be_faster_as_rows().then(|| Trial::new(most as u64)).filter(|_| !ranges.as_rows);
        Scan { ranges, snapshot, plan, running: vec![], most, stage, rows: 0 }
    }

    /// The next rows, from any of the connections. `None` once there are no more. After an error, there are none either.
    ///
    /// Whoever drops this before it's done can call it again.
    pub async fn next(&mut self) -> Result<Option<Part>> {
        if self.stage == Stage::New {
            let is_careful = self.is_careful();
            self.stage = if is_careful { Stage::First } else { Stage::All };
            self.add_connections(if is_careful { 1 } else { self.most });
        }
        loop {
            if self.stage == Stage::Next && !self.is_careful() {
                self.stage = Stage::All;
                self.add_connections(self.most);
            }
            self.go_on_without_late_ones();
            if self.running.is_empty() {
                return Ok(None);
            }
            let look_again = self.running.iter().filter_map(|running| if let State::Opening(_, until) = running.state { Some(until) } else { None }).min();
            let happened = poll_fn(|cx| {
                for number in 0..self.running.len() {
                    if let Poll::Ready(happened) = self.running[number].next.as_mut().poll(cx) {
                        // Whoever was served comes last next time.
                        drop(self.running.remove(number));
                        return Poll::Ready(happened);
                    }
                }
                Poll::Pending
            });
            let happened = match look_again {
                None => happened.await,
                Some(until) => match timeout_at(until.max(Instant::now() + LOOK_AGAIN).into(), happened).await {
                    Ok(happened) => happened,
                    Err(_) => continue,
                },
            };
            let part = match happened {
                Happened::Event(busy, Ok(event)) => self.handle(busy, event),
                // Somebody wants to change the table, and waits for another connection of ours.
                Happened::Event(busy, Err(Error::Server(error))) if error.code == LOCKED && !busy.open.is_first && busy.rows == 0 => {
                    self.give_back(busy);
                    Ok(None)
                }
                Happened::Event(busy, Err(error)) => {
                    self.recover(busy.open);
                    Err(error)
                }
                Happened::Opened(range, Ok(open)) => {
                    self.wait_for(Busy { open, ranges: [range].into(), rows: 0, started: Instant::now() });
                    Ok(None)
                }
                // The server may not want any more connections, or this one has ended up on another server. It's fine with those that are there.
                Happened::Opened(range, Err(error)) => {
                    self.ranges.returned.push(range);
                    let has_others = !self.running.is_empty() || !self.snapshot.idle.lock().unwrap().is_empty();
                    if self.running.is_empty() && has_others {
                        self.add_connections(1);
                    }
                    if has_others { Ok(None) } else { Err(error) }
                }
            };
            match part {
                Ok(None) => {}
                Ok(part) => {
                    self.others_may_help();
                    return Ok(part);
                }
                Err(error) => {
                    self.start_to_stop();
                    self.stage = Stage::All;
                    return Err(error);
                }
            }
        }
    }

    /// Whether it only asks for one range at a time so far, because that may be enough. After a few of them, that isn't likely anymore.
    pub fn is_careful(&self) -> bool {
        self.plan.can_end_early && self.ranges.size < MANY_PAGES || self.plan.first.is_some() && !self.plan.parts.is_empty()
    }

    /// Once somebody goes on, it's worth it to have more connections.
    fn others_may_help(&mut self) {
        if self.stage == Stage::First {
            self.stage = Stage::Next;
        }
    }

    /// Programs such as PgBouncer have only so many connections to the server. They let everybody in, but then the others wait until one is free, for minutes, and it's us who have them. So if one should be there by now,
    /// and another one has nothing to do, that one reads its range.
    fn go_on_without_late_ones(&mut self) {
        let is_late = |running: &Running| matches!(running.state, State::Opening(_, until) if until <= Instant::now());
        while let Some(late) = self.running.iter().position(is_late) && let Some(open) = self.snapshot.idle() {
            // This closes it, so nobody has to answer it anymore.
            let State::Opening(range, _) = self.running.swap_remove(late).state else { unreachable!("only these can be late") };
            self.snapshot.most.store(self.snapshot.connections().max(1), Relaxed);
            self.read(open, range);
        }
    }

    /// Up to so many. If others use them, there can be fewer, but the first one is always there. Otherwise, this could wait for another scan that waits for this one.
    fn add_connections(&mut self, count: usize) {
        while self.running.len() < count {
            let idle = self.snapshot.idle();
            if idle.is_none() && !self.running.is_empty() && self.snapshot.connections() >= self.snapshot.most.load(Relaxed) {
                return;
            }
            let Some(range) = self.ranges.next() else {
                self.snapshot.idle.lock().unwrap().extend(idle);
                return;
            };
            if let Some(open) = idle {
                self.read(open, range);
                continue;
            }
            let (snapshot, plan, counted) = (self.snapshot.clone(), self.plan.clone(), Counted::new(&self.snapshot.count));
            let next = Box::pin(async move { Happened::Opened(range, snapshot.open_another(&plan, range, counted).await) });
            self.running.push(Running { state: State::Opening(range, Instant::now() + self.snapshot.server.time_for_opening()), next });
        }
    }

    /// Asks for a range over a connection that has nothing to do.
    fn read(&mut self, mut open: Open, range: Range) {
        self.plan.ask(&mut open.connection, range).expect("there are few parameters, and names have no zero in them");
        self.wait_for(Busy { open, ranges: [range].into(), rows: 0, started: Instant::now() });
    }

    /// Leaves the ranges of a connection to others. If there are none, it's tried again, best with the first one.
    fn give_back(&mut self, Busy { open, ranges, .. }: Busy) {
        self.ranges.returned.extend(ranges);
        self.recover(open);
        if self.running.is_empty() {
            self.add_connections(1);
        }
    }

    /// Makes a connection usable again on which a query has failed, if that's possible.
    fn recover(&self, open: Open) {
        let snapshot = self.snapshot.clone();
        self.snapshot.server.start(&self.snapshot.runtime, async move {
            if let Ok(Some(open)) = timeout(PATIENCE, open.go_back(&snapshot.server)).await {
                snapshot.idle.lock().unwrap().push(open);
            }
        });
    }

    fn wait_for(&mut self, mut busy: Busy) {
        let state = State::Reading(busy.open.connection.canceller());
        let next = Box::pin(async move {
            let event = busy.open.connection.next().await;
            Happened::Event(busy, event)
        });
        self.running.push(Running { state, next });
    }

    /// Something that it has just decided, for the record.
    pub fn take_note(&mut self) -> Option<String> {
        self.ranges.note.take()
    }

    /// Goes on with a connection that something has come from.
    fn handle(&mut self, mut busy: Busy, event: Event) -> Result<Option<Part>> {
        let mut part = None;
        match event {
            Event::Columns(columns) => {
                self.plan.check(&columns)?;
                busy.rows = 0;
                // The server starts with the next one right after this one, without waiting for us.
                if !self.is_careful() {
                    self.ask_for_more(&mut busy)?;
                }
            }
            Event::Rows(rows) => {
                let first = busy.ranges[0].first * self.plan.rows_per_page + busy.rows;
                busy.rows += rows.len() as u64;
                self.rows += rows.len() as u64;
                if self.plan.groups.is_some() && self.rows > self.plan.most_groups {
                    return Err(Error::Table(format!("it has more than {} groups, which is too many", self.plan.most_groups)));
                }
                part = Some(Part { rows, first });
            }
            Event::Done(_) => {
                self.ranges.finished(busy.ranges[0], busy.started.elapsed());
                // The server has gone on with the next one. If that has groups, we only hear of it once they're all there.
                busy.started = Instant::now();
                let has_enough = self.plan.first.as_ref().is_some_and(|(_, rows)| !self.plan.parts.is_empty() && busy.rows >= *rows as u64);
                self.ranges.is_done |= has_enough;
                self.ranges.as_rows |= self.plan.returned_too_many_groups(busy.ranges[0], busy.rows);
                // It may not have had any rows.
                self.others_may_help();
            }
            Event::Paused => return Err(Error::Broken("it has stopped before the end".into())),
            Event::Ready(_) => {
                busy.ranges.pop_front();
                if busy.ranges.is_empty() {
                    self.ask_for_more(&mut busy)?;
                }
                if busy.ranges.is_empty() {
                    self.snapshot.idle.lock().unwrap().push(busy.open);
                    return Ok(None);
                }
            }
        }
        self.wait_for(busy);
        Ok(part)
    }

    fn ask_for_more(&mut self, busy: &mut Busy) -> Result<()> {
        if let Some(range) = self.ranges.next() {
            self.plan.ask(&mut busy.open.connection, range)?;
            busy.ranges.push_back(range);
        }
        Ok(())
    }

    /// Tells the server that nobody needs the rest, and waits until it has stopped. Whoever can't wait just drops the scan, and then it's the same, but next to everything else.
    pub async fn stop(mut self) {
        self.start_to_stop();
        self.snapshot.server.settle().await;
    }

    /// The connections can be used again after that. That matters most for the first one, because others need it to see the same data.
    fn start_to_stop(&mut self) {
        for running in std::mem::take(&mut self.running) {
            let snapshot = self.snapshot.clone();
            let until = if let State::Opening(_, until) = running.state { until } else { Instant::now() + PATIENCE };
            self.snapshot.server.start(&self.snapshot.runtime, async move {
                if let Ok(Some(open)) = timeout_at(until.into(), running.stop(&snapshot.server)).await {
                    snapshot.idle.lock().unwrap().push(open);
                }
            });
        }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.start_to_stop();
    }
}

impl Open {
    /// After an error, it can be used again once the server has forgotten that. If nobody will, it's just closed.
    async fn go_back(mut self, server: &Server) -> Option<Open> {
        if server.is_over() {
            self.connection.close_after(server.last_answer()).await;
            return None;
        }
        let connection = &mut self.connection;
        // A server could cancel this as well, if it takes it long to get there.
        for _ in 0..2 {
            connection.send(&[Query::new(GO_BACK)]).ok()?;
            let mut transaction = Transaction::Failed;
            while !connection.is_idle() {
                // The first error says that it was stopped, and the next one that a query after that can't run.
                if let Ok(Event::Ready(after)) = connection.next().await {
                    transaction = after;
                }
                if connection.is_over() {
                    return None;
                }
            }
            if transaction == Transaction::Open {
                return Some(self);
            }
        }
        None
    }
}

impl Running {
    /// Returns the connection if it can be used again.
    async fn stop(mut self, server: &Server) -> Option<Open> {
        let mut has_failed = false;
        let mut open = match (&mut self.next).now_or_never() {
            Some(Happened::Event(Busy { open, .. }, event)) => {
                has_failed = event.is_err();
                open
            }
            Some(Happened::Opened(_, open)) => open.ok()?,
            None => {
                // If nobody can be asked to stop, such as a pool that's full, the rest comes. Without this connection, others couldn't see the snapshot anymore.
                if let State::Reading(canceller) = &self.state && canceller.cancel().await.is_err() && server.is_over() {
                    return None;
                }
                match self.next.await {
                    Happened::Event(Busy { open, .. }, _) => return open.go_back(server).await,
                    // It was just being opened, and has asked for its first range already.
                    Happened::Opened(_, open) => open.ok()?,
                }
            }
        };
        // Often, everything is here already, and there's nothing to stop.
        while !open.connection.is_idle() && let Some(event) = open.connection.next().now_or_never() {
            has_failed |= event.is_err();
            if open.connection.is_over() {
                return None;
            }
        }
        if open.connection.is_idle() && !has_failed {
            return Some(open);
        }
        if !open.connection.is_idle() && open.connection.canceller().cancel().await.is_err() && server.is_over() {
            return None;
        }
        open.go_back(server).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads a table with four connections, where a page takes this long in each way. Returns how many pages came as rows, and how many until that was decided.
    fn trial(rows: f64, groups: f64) -> (u64, u64) {
        const PAGES: u64 = 100_000;
        let mut ranges = Ranges::new(Some(Pages { all: PAGES, most: PAGES, rows: 100 }), 0, 4, MANY_PAGES);
        ranges.trial = Some(Trial::new(4));
        let time = |range: Range| if range.as_rows { rows } else { groups } * (range.end.unwrap_or(PAGES) - range.first) as f64;
        // When each connection is done, with what it reads and what it has asked for after that.
        let mut busy: Vec<(f64, Range, Option<Range>)> = vec![];
        for _ in 0..4 {
            let range = ranges.next().unwrap();
            let next = ranges.next();
            busy.push((time(range), range, next));
        }
        let (mut pages_of_rows, mut until_known) = (0, None);
        while !busy.is_empty() {
            let first = (0..busy.len()).min_by(|a, b| busy[*a].0.total_cmp(&busy[*b].0)).unwrap();
            let (now, range, next) = busy.remove(first);
            pages_of_rows += if range.as_rows { range.end.unwrap_or(PAGES) - range.first } else { 0 };
            ranges.finished(range, Duration::from_secs_f64(time(range)));
            if ranges.trial.is_none() && until_known.is_none() {
                until_known = Some(ranges.next);
            }
            if let Some(next) = next {
                let after = ranges.next();
                busy.push((now + time(next), next, after));
            }
        }
        (pages_of_rows, until_known.unwrap())
    }

    #[test]
    fn groups_or_rows() {
        // Over a slow network, only very few pages come as rows.
        let (pages, _) = trial(500e-6, 30e-6);
        assert_eq!(pages, FIRST_PAGES);
        // If it's close, a few more do on each connection.
        let (pages, _) = trial(35e-6, 30e-6);
        assert_eq!(pages, 21 * FIRST_PAGES);
        // If rows are faster, nearly all of them come like that.
        let (pages, known) = trial(20e-6, 30e-6);
        assert!(pages > 80_000 && known < 20 * MANY_PAGES, "{pages}, {known}");
    }
}
