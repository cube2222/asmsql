//! Reads tables: which connections there are, what each of them asks for, and what comes back.
//!
//! All connections see the same data, because they take over the snapshot of the first one. A table is read in ranges of pages, and each of them is a query of its own. So a `LIMIT` stops early, and several connections
//! can share a table without agreeing on anything before.

use crate::{
    Canceller, Column, Connection, Error, Event, Query, Result, Rows, Server,
    catalog::{Name, Pages, Questions, Relation, relations},
    kernels::{Field, Shape},
    types::{Reading, quoted},
};
use std::{
    collections::VecDeque,
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering::Relaxed}},
    task::Poll,
    time::{Duration, Instant},
};
use tokio::time::timeout;

/// Only reading, and always the same data.
const BEGIN: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// Whatever is shown as text looks the same for everybody. And if we're gone without saying so, the server notices it while it calculates something. It only knows that since version 14, so it isn't an error if it
/// can't.
const SETTINGS: &str = "SELECT set_config(name, CASE name WHEN 'TimeZone' THEN 'UTC' WHEN 'DateStyle' THEN 'ISO' WHEN 'client_connection_check_interval' THEN '10s' ELSE 'postgres' END, true)
FROM pg_catalog.pg_settings WHERE name IN ('TimeZone', 'DateStyle', 'IntervalStyle', 'client_connection_check_interval')";

const EXPORT: &str = "SELECT pg_catalog.pg_export_snapshot()";

/// Stopping a query is an error for the server, and after one, a transaction can only end. But others need the snapshot for as long as the transaction is there. So everything happens after this, and
/// [`GO_BACK`] forgets the error.
const REMEMBER: &str = "SAVEPOINT before";
const GO_BACK: &str = "ROLLBACK TO SAVEPOINT before";

/// How many connections there are at most, unless somebody says something else. With eight cores in the server, more hardly help.
pub const CONNECTIONS: usize = 4;

/// A connection should have about so many pages to read, or it isn't worth opening it.
const PAGES_PER_CONNECTION: u64 = 1000;

/// The first range of a scan. That's less than a millisecond of work.
const FIRST_PAGES: u64 = 100;

/// How long the server should work on a range. The time for understanding the query makes no difference then, and new conditions are still used soon.
const TIME: Duration = Duration::from_millis(100);

/// How long to wait for a server that has to stop. What's on its way still has to be read.
const PATIENCE: Duration = Duration::from_secs(10);

/// What a server knew at one moment. As long as this is there, all of its tables can be read as they were then, any number of times.
pub struct Snapshot {
    server: Arc<Server>,
    /// What others need to see the same.
    name: String,
    /// Connections that nobody uses right now.
    idle: Mutex<Vec<Open>>,
    /// How many there are, with those that are used.
    count: Arc<AtomicUsize>,
    most: usize,
}

/// A connection that sees the snapshot. It counts until it's gone.
struct Open {
    connection: Connection,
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
        let mut connection = server.connect(&[&first[..], &questions.queries(&parameters)].concat()).await?;
        // Thousands of columns with their statistics have a few MB.
        let results = connection.tables(256 << 20).await?;
        let [_, _, exported, _, about @ ..] = &results[..] else { return Err(Error::Broken("some answers are missing".into())) };
        let name = exported.rows.first().and_then(|row| row.first()?.clone()).and_then(|name| String::from_utf8(name).ok()).ok_or(Error::Broken("the snapshot has no name".into()))?;
        let relations = relations(names, about)?;
        let idle = Mutex::new(vec![Open { connection, _counted: counted }]);
        Ok((Arc::new(Snapshot { server, name, idle, count, most: most_connections.max(1) }), relations))
    }

    /// How many connections there are.
    pub fn connections(&self) -> usize {
        self.count.load(Relaxed)
    }

    /// Opens a connection that sees the same data, and already asks for something.
    async fn open_another(&self, sql: &str, counted: Counted) -> Result<Open> {
        // It's only made of letters and digits, but who knows what a server sends.
        let import = format!("SET TRANSACTION SNAPSHOT '{}'", self.name.replace('\'', "''"));
        let mut connection = self.server.connect(&[BEGIN, &import, SETTINGS, REMEMBER].map(|sql| Query::new(sql).as_text())).await?;
        connection.send(&[Query::new(sql)])?;
        connection.tables(1 << 20).await?;
        Ok(Open { connection, _counted: counted })
    }
}

/// Which columns of a table are read, and how.
#[derive(Clone, Debug)]
pub struct Plan {
    /// Everything of the query before the condition about pages.
    sql: String,
    /// What comes back, in that order.
    pub shape: Shape,
    /// For each column that somebody wants: its place in there, and what else has to be known.
    pub columns: Vec<PlannedColumn>,
    pages: Option<Pages>,
    /// How many rows there can be for each page number, in all partitions together.
    rows_per_page: u64,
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
    pub fn new(relation: &Relation, wanted: &[(usize, Reading)]) -> Plan {
        let mut order: Vec<usize> = (0..wanted.len()).collect();
        let is_nullable = |number: usize| !relation.columns[wanted[number].0].is_never_null;
        order.sort_by_key(|number| (wanted[*number].1.sent.kind().sent().is_none(), is_nullable(*number)));
        let name = |number: usize| &relation.columns[wanted[number].0].name;
        let list: Vec<String> = order.iter().map(|number| quoted(name(*number)) + wanted[*number].1.cast).collect();
        let shape = Shape { fields: order.iter().map(|number| wanted[*number].1.field(is_nullable(*number))).collect::<Vec<Field>>() };
        let columns = (0..wanted.len()).map(|number| {
            let place = order.iter().position(|other| *other == number).expect("all of them are in there");
            PlannedColumn { name: name(number).clone(), place, reading: wanted[number].1.clone() }
        });
        let pages = relation.pages;
        let rows_per_page = pages.map_or(1, |pages| pages.rows * pages.all.div_ceil(pages.most.max(1)).max(1));
        Plan { sql: format!("SELECT {} FROM {}.{}", list.join(", "), quoted(&relation.schema), quoted(&relation.name)), shape, columns: columns.collect(), pages, rows_per_page }
    }

    fn sql(&self, range: Range) -> String {
        match range {
            Range { is_all: true, .. } => self.sql.clone(),
            // Whatever comes after the last page that we know about isn't left out, although nobody should see anything there.
            Range { first, end: None, .. } => format!("{} WHERE ctid >= '({first},0)'", self.sql),
            Range { first, end: Some(end), .. } => format!("{} WHERE ctid >= '({first},0)' AND ctid < '({end},0)'", self.sql),
        }
    }

    /// Whether the server really sends what was planned. Somebody could have changed the table since then.
    fn check(&self, columns: &[Column]) -> Result<()> {
        let mut from = vec![(0, 0); self.columns.len()];
        self.columns.iter().for_each(|column| from[column.place] = column.reading.from);
        if columns.iter().map(|column| (column.ty, column.modifier)).ne(from) {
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
}

/// Decides which range comes next.
struct Ranges {
    pages: Option<Pages>,
    next: u64,
    /// How many pages it gets.
    size: u64,
    is_done: bool,
    connections: u64,
    /// Some that nobody could read so far.
    returned: Vec<Range>,
}

impl Ranges {
    fn new(pages: Option<Pages>, connections: u64) -> Ranges {
        Ranges { pages, next: 0, size: FIRST_PAGES, is_done: false, connections, returned: vec![] }
    }

    /// Takes the next one.
    fn next(&mut self) -> Option<Range> {
        if self.is_done || !self.returned.is_empty() {
            return self.returned.pop();
        }
        let first = self.next;
        let Some(Pages { most, .. }) = self.pages else {
            self.is_done = true;
            return Some(Range { first, end: None, is_all: true });
        };
        // At the end, all connections should be busy for about as long.
        let size = self.size.min((most.saturating_sub(first) / (2 * self.connections)).max(FIRST_PAGES));
        self.next = first + size;
        self.is_done = self.next >= most;
        Some(Range { first, end: (!self.is_done).then_some(self.next), is_all: first == 0 && self.is_done })
    }

    /// A range is finished, and took this long. The next ones should take about [`TIME`].
    fn finished(&mut self, range: Range, time: Duration) {
        let Some(end) = range.end else { return };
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
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    New,
    /// With a single connection. If only a few rows are needed, that's enough, and others would only cost time.
    First,
    /// The first rows are gone. If somebody wants more, the others are opened.
    Next,
    All,
}

/// A connection that somebody waits for.
struct Running {
    /// `None` while it's opened.
    canceller: Option<Canceller>,
    next: Pin<Box<dyn Future<Output = Happened> + Send>>,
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
        let pages = plan.pages.map_or(0, |pages| pages.all);
        let most = (pages / PAGES_PER_CONNECTION).clamp(1, snapshot.most as u64) as usize;
        Scan { ranges: Ranges::new(plan.pages, most as u64), snapshot, plan, running: vec![], most, stage: Stage::New }
    }

    /// The next rows, from any of the connections. `None` once there are no more. After an error, there are none either.
    ///
    /// Whoever drops this before it's done can call it again.
    pub async fn next(&mut self) -> Result<Option<Part>> {
        if self.stage == Stage::New {
            self.stage = Stage::First;
            self.add_connections(1);
        }
        loop {
            if self.stage == Stage::Next {
                self.stage = Stage::All;
                self.add_connections(self.most);
            }
            if self.running.is_empty() {
                return Ok(None);
            }
            let happened = poll_fn(|cx| {
                for number in 0..self.running.len() {
                    if let Poll::Ready(happened) = self.running[number].next.as_mut().poll(cx) {
                        // Whoever was served comes last next time.
                        drop(self.running.remove(number));
                        return Poll::Ready(happened);
                    }
                }
                Poll::Pending
            }).await;
            let part = match happened {
                Happened::Event(busy, Ok(event)) => self.handle(busy, event),
                Happened::Event(_, Err(error)) => Err(error),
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
                    self.running.clear();
                    self.stage = Stage::All;
                    return Err(error);
                }
            }
        }
    }

    /// Once somebody goes on, it's worth it to have more connections.
    fn others_may_help(&mut self) {
        if self.stage == Stage::First {
            self.stage = Stage::Next;
        }
    }

    /// Up to so many. If others use them, there can be fewer, but the first one is always there. Otherwise, this could wait for another scan that waits for this one.
    fn add_connections(&mut self, count: usize) {
        while self.running.len() < count {
            let idle = self.snapshot.idle.lock().unwrap().pop();
            if idle.is_none() && !self.running.is_empty() && self.snapshot.connections() >= self.snapshot.most {
                return;
            }
            let Some(range) = self.ranges.next() else {
                self.snapshot.idle.lock().unwrap().extend(idle);
                return;
            };
            let sql = self.plan.sql(range);
            if let Some(mut open) = idle {
                open.connection.send(&[Query::new(&sql)]).expect("there are no parameters, and names have no zero in them");
                self.wait_for(Busy { open, ranges: [range].into(), rows: 0, started: Instant::now() });
                continue;
            }
            let (snapshot, counted) = (self.snapshot.clone(), Counted::new(&self.snapshot.count));
            let next = Box::pin(async move { Happened::Opened(range, snapshot.open_another(&sql, counted).await) });
            self.running.push(Running { canceller: None, next });
        }
    }

    fn wait_for(&mut self, mut busy: Busy) {
        let canceller = Some(busy.open.connection.canceller());
        let next = Box::pin(async move {
            let event = busy.open.connection.next().await;
            Happened::Event(busy, event)
        });
        self.running.push(Running { canceller, next });
    }

    /// Goes on with a connection that something has come from.
    fn handle(&mut self, mut busy: Busy, event: Event) -> Result<Option<Part>> {
        let mut part = None;
        match event {
            Event::Columns(columns) => {
                self.plan.check(&columns)?;
                (busy.rows, busy.started) = (0, Instant::now());
                // The server starts with this one right after the current one, without waiting for us.
                self.ask_for_more(&mut busy)?;
            }
            Event::Rows(rows) => {
                let first = busy.ranges[0].first * self.plan.rows_per_page + busy.rows;
                busy.rows += rows.len() as u64;
                part = Some(Part { rows, first });
            }
            Event::Done(_) => {
                self.ranges.finished(busy.ranges[0], busy.started.elapsed());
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
            busy.open.connection.send(&[Query::new(&self.plan.sql(range))])?;
            busy.ranges.push_back(range);
        }
        Ok(())
    }

    /// Tells the server that nobody needs the rest, and waits until it has stopped. This can take a while, so it's best done next to something else. Without this, the connections are just closed. Then the server only
    /// notices that once it wants to send something, and other tables of the snapshot can't be read anymore if the first connection was one of them.
    pub async fn stop(&mut self) {
        self.ranges.is_done = true;
        self.ranges.returned.clear();
        let stopping: Vec<_> = std::mem::take(&mut self.running).into_iter().map(|running| tokio::spawn(timeout(PATIENCE, running.stop()))).collect();
        for stopped in stopping {
            if let Ok(Ok(Some(open))) = stopped.await {
                self.snapshot.idle.lock().unwrap().push(open);
            }
        }
    }
}

impl Running {
    /// Returns the connection if it can be used again. If it's just being opened, that isn't worth it.
    async fn stop(self) -> Option<Open> {
        self.canceller?.cancel().await.ok()?;
        let Happened::Event(Busy { open: Open { mut connection, _counted }, .. }, _) = self.next.await else { return None };
        connection.send(&[Query::new(GO_BACK)]).ok()?;
        while !connection.is_idle() {
            // The first error says that it was stopped, and the next one that a query after that can't run.
            _ = connection.next().await;
            if connection.is_over() {
                return None;
            }
        }
        Some(Open { connection, _counted })
    }
}
