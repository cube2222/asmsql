//! Queries, and what comes back.

use crate::{
    Error, Result, Secret, ServerError,
    cancel::Canceller,
    error::broken,
    messages::{Column, Fields, Format, columns, server_error, write, write_text},
    route::Route,
    rows::Rows,
    wire::{Next, Wire},
};
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    sync::{Arc, atomic::{AtomicBool, Ordering::Relaxed}},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, time::{Instant, timeout, timeout_at}};

/// How many hints and warnings are kept if nobody looks at them.
const MOST_NOTICES: usize = 20;

/// A server has about 15 of them.
const MOST_PARAMETERS: usize = 100;

/// A connection to a [server](crate::Server) that has let us in.
///
/// ```ignore
/// connection.send(&[Query::new("BEGIN READ ONLY"), Query::new("SELECT id FROM orders")])?;
/// while let event = connection.next().await? { ... }
/// ```
///
/// Several queries can be sent at once, and only then it waits for the first answer. That matters more than anything else if the server is far away.
pub struct Connection {
    wire: Wire,
    session: Session,
    /// How to get there, for cancelling.
    route: Route,
    /// What the server still has to answer, in this order.
    expected: VecDeque<Expected>,
    /// How many columns the rows have that come next. `None` if there can't be any rows.
    columns: Option<usize>,
    transaction: Transaction,
    /// Whether somebody has used it before, for another statement. Then it can be gone although it looks fine, because nobody was listening.
    pub(crate) is_used: bool,
    early: Option<Early>,
    /// Nothing that comes after this makes sense anymore.
    is_over: bool,
}

/// Queries that were sent before the server had let us in, until something comes back.
///
/// Programs between us and a server could forget whatever comes together with a message for logging in, because nobody else sends anything there. So if it takes a while, we ask for something
/// that nobody forgets now. If the answer to that comes first, the queries are lost, and are sent again. If they only take long, nothing happens.
pub(crate) struct Early {
    pub messages: Vec<u8>,
    pub ask_at: Instant,
    /// If they are lost, this gets true, and nobody tries it again.
    pub is_careful: Arc<AtomicBool>,
    pub has_asked: bool,
    /// What's sent after that has to wait, because it can't come before them.
    pub held: Vec<u8>,
    pub held_expected: VecDeque<Expected>,
}

/// What the server says about itself.
#[derive(Debug, Default)]
pub struct Session {
    /// Settings that it tells everybody, such as `server_version` or `in_hot_standby`.
    pub parameters: BTreeMap<String, String>,
    /// For cancelling: which process on the server it is, and a key that only we know.
    pub(crate) process: i32,
    pub(crate) key: Secret,
    notices: VecDeque<ServerError>,
}

/// An answer that's missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expected {
    Parsed,
    Bound,
    Described,
    Finished,
    /// The end of everything that was sent together.
    Ready,
    /// What we have [asked for](Early), and the end of that. Nobody else has to know.
    Closed,
    Unnoticed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transaction {
    None,
    Open,
    /// Something in it has failed, so all that's left is to end it.
    Failed,
}

/// A single statement.
#[derive(Clone, Copy, Debug)]
pub struct Query<'a> {
    pub sql: &'a str,
    /// What `$1`, `$2` and so on stand for. That's never a part of the text, so nothing in there needs quotes.
    pub parameters: &'a [Parameter<'a>],
    /// How all of its values are written.
    pub results: Format,
    /// Stops after that many rows, until somebody asks for [more](Connection::more). 0 stands for all of them. That's only possible for the last query of several ones, and within a
    /// transaction that has started with `BEGIN`.
    pub most: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Parameter<'a> {
    /// The number of its type in `pg_type`, or 0 if the server should find it out.
    pub ty: u32,
    pub format: Format,
    pub value: Option<&'a [u8]>,
}

/// What has come back.
pub enum Event {
    /// The next query runs. There are no columns if it has no result, such as `BEGIN`.
    Columns(Vec<Column>),
    /// Some of its rows.
    Rows(Rows),
    /// It's done. That's what the server says about it, such as `SELECT 5`.
    Done(String),
    /// It has stopped after [`Query::most`] rows. There may be more, but that's not certain.
    Paused,
    /// Everything that was sent together is done.
    Ready(Transaction),
}

/// All rows of a small result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Option<Vec<u8>>>>,
}

impl<'a> Query<'a> {
    pub fn new(sql: &'a str) -> Query<'a> {
        Query { sql, parameters: &[], results: Format::Binary, most: 0 }
    }

    pub fn as_text(self) -> Query<'a> {
        Query { results: Format::Text, ..self }
    }
}

/// Messages that can come at any time: a notice, a setting that has changed, or something for `LISTEN`. Returns whether it was one of them.
pub fn asynchronous(kind: u8, session: &mut Session, fields: &mut Fields) -> Result<bool> {
    match kind {
        b'N' => {
            if session.notices.len() == MOST_NOTICES {
                session.notices.pop_front();
            }
            session.notices.push_back(server_error(Fields(fields.0))?);
        }
        b'S' => {
            let (name, value) = (fields.text()?, fields.text()?);
            if session.parameters.len() < MOST_PARAMETERS || session.parameters.contains_key(&name) {
                session.parameters.insert(name, value);
            }
        }
        b'A' => {}
        _ => return Ok(false),
    }
    Ok(true)
}

/// Writes messages for some queries, and what has to come back.
pub(crate) fn encode(queries: &[Query], to: &mut Vec<u8>, expected: &mut VecDeque<Expected>) -> Result<()> {
    if queries.iter().any(|query| query.sql.contains('\0') || query.parameters.len() > u16::MAX as usize) {
        return Err(Error::Settings("a query for PostgreSQL has a zero in its text, or more than 65,535 parameters".into()));
    }
    let code = |format: Format| (format == Format::Binary) as i16;
    for Query { sql, parameters, results, most } in queries {
        let count = (parameters.len() as u16).to_be_bytes();
        // Nobody uses it a second time, so it has no name.
        write(to, b'P', |to| {
            write_text(to, b"");
            write_text(to, sql.as_bytes());
            to.extend(count);
            parameters.iter().for_each(|parameter| to.extend(parameter.ty.to_be_bytes()));
        });
        write(to, b'B', |to| {
            [b"", b""].into_iter().for_each(|name| write_text(to, name));
            to.extend(count);
            parameters.iter().for_each(|parameter| to.extend(code(parameter.format).to_be_bytes()));
            to.extend(count);
            for Parameter { value, .. } in *parameters {
                to.extend(value.map_or(-1, |value| value.len() as i32).to_be_bytes());
                to.extend(value.unwrap_or_default());
            }
            to.extend([1, code(*results)].map(i16::to_be_bytes).as_flattened());
        });
        write(to, b'D', |to| write_text(to, b"P"));
        run(*most, to);
        expected.extend([Expected::Parsed, Expected::Bound, Expected::Described, Expected::Finished]);
    }
    if !queries.is_empty() {
        end(to);
        expected.push_back(Expected::Ready);
    }
    Ok(())
}

fn run(most: u32, to: &mut Vec<u8>) {
    write(to, b'E', |to| {
        write_text(to, b"");
        to.extend(most.min(i32::MAX as u32).to_be_bytes());
    });
}

fn end(to: &mut Vec<u8>) {
    write(to, b'S', |_| {});
}

impl Connection {
    pub(crate) fn new(wire: Wire, session: Session, route: Route, expected: VecDeque<Expected>, early: Option<Early>) -> Connection {
        Connection { wire, session, route, expected, columns: None, transaction: Transaction::None, is_used: false, early, is_over: false }
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// A row that's longer is an error. Without this, that's 1 GB, and it takes as much memory while it's read.
    pub fn set_longest_row(&mut self, bytes: usize) {
        self.wire.set_longest_row(bytes);
    }

    /// Hints and warnings since the last time that somebody has asked.
    pub fn notices(&mut self) -> Vec<ServerError> {
        std::mem::take(&mut self.session.notices).into()
    }

    /// Adds some queries. They run one after the other, and once one fails, all others of them are left out. They're sent with the next [`flush`](Self::flush) or
    /// [`next`](Self::next).
    pub fn send(&mut self, queries: &[Query]) -> Result<()> {
        match &mut self.early {
            Some(early) => encode(queries, &mut early.held, &mut early.held_expected),
            None => encode(queries, self.wire.outgoing(), &mut self.expected),
        }
    }

    pub(crate) fn send_encoded(&mut self, messages: &[u8], expected: &VecDeque<Expected>) {
        self.wire.outgoing().extend(messages);
        self.expected.extend(expected);
    }

    /// Goes on with a query that's [paused](Event::Paused), for that many rows.
    pub fn more(&mut self, most: u32) {
        run(most, self.wire.outgoing());
        end(self.wire.outgoing());
        self.expected.extend([Expected::Finished, Expected::Ready]);
    }

    /// Sends everything that was added, without waiting for any answer.
    pub async fn flush(&mut self) {
        self.wire.flush().await;
    }

    /// Waits until something comes that [`next`](Self::next) would return, or at least a part of it.
    pub(crate) async fn arrival(&mut self) -> Result<()> {
        self.wire.arrival().await
    }

    /// Whether everything that was sent is answered.
    pub fn is_idle(&self) -> bool {
        self.expected.iter().all(|expected| matches!(expected, Expected::Closed | Expected::Unnoticed)) && self.early.as_ref().is_none_or(|early| early.held_expected.is_empty())
    }

    /// Whether it can still be used.
    pub fn is_over(&self) -> bool {
        self.is_over
    }

    /// The next thing that comes back. If it's an error of the server, the queries after that one are left out, and the next thing is [`Event::Ready`]. After any other error, the
    /// connection is over.
    ///
    /// It only reads from the network while somebody waits for this. So if nobody takes the rows, the server has to wait, and no memory is needed for them. Whoever drops this before it's
    /// done can call it again.
    pub async fn next(&mut self) -> Result<Event> {
        if self.is_over {
            return Err(Error::Lost(io::Error::new(io::ErrorKind::NotConnected, "it's over already")));
        }
        let event = self.next_event().await;
        self.is_over = match &event {
            Ok(_) => false,
            Err(Error::Server(error)) => error.is_fatal(),
            Err(_) => true,
        };
        event
    }

    async fn next_event(&mut self) -> Result<Event> {
        loop {
            let expected = self.expected.front().copied();
            let columns = self.columns.filter(|_| expected == Some(Expected::Finished));
            let next = match &mut self.early {
                Some(early) if !early.has_asked => match timeout_at(early.ask_at, self.wire.next(columns)).await {
                    Ok(next) => next?,
                    Err(_) => {
                        early.has_asked = true;
                        // A statement without a name, which doesn't have to be there.
                        write(self.wire.outgoing(), b'C', |to| to.extend(b"S\0"));
                        end(self.wire.outgoing());
                        self.expected.extend([Expected::Closed, Expected::Unnoticed]);
                        continue;
                    }
                },
                _ => self.wire.next(columns).await?,
            };
            let (kind, range) = match next {
                Next::Rows(rows) => return Ok(Event::Rows(rows)),
                Next::Message(kind, range) => (kind, range),
            };
            let mut fields = self.wire.fields(range.clone());
            if asynchronous(kind, &mut self.session, &mut fields)? {
                continue;
            }
            if let Some(early) = self.early.take() {
                let is_lost = kind == b'3' && early.has_asked;
                if is_lost {
                    early.is_careful.store(true, Relaxed);
                    self.expected.retain(|expected| !matches!(expected, Expected::Closed | Expected::Unnoticed));
                    self.expected.push_front(Expected::Unnoticed);
                    self.wire.outgoing().extend(early.messages);
                }
                self.wire.outgoing().extend(early.held);
                self.expected.extend(early.held_expected);
                if is_lost {
                    continue;
                }
                fields = self.wire.fields(range);
            }
            if kind == b'E' {
                let error = server_error(fields)?;
                // Everything up to the end of what was sent together is left out.
                while self.expected.front().is_some_and(|expected| *expected != Expected::Ready) {
                    self.expected.pop_front();
                }
                return Err(Error::Server(Box::new(error)));
            }
            let event = match (expected, kind) {
                (Some(Expected::Parsed), b'1') | (Some(Expected::Bound), b'2') | (Some(Expected::Closed), b'3') => None,
                (Some(Expected::Described), b'T') => {
                    let columns = columns_of(fields)?;
                    self.columns = Some(columns.len());
                    self.expected.pop_front();
                    return Ok(Event::Columns(columns));
                }
                (Some(Expected::Described), b'n') => {
                    self.columns = None;
                    Some(Event::Columns(vec![]))
                }
                (Some(Expected::Finished), b'C') => {
                    let tag = fields.text()?;
                    fields.end()?;
                    self.expected.pop_front();
                    return Ok(Event::Done(tag));
                }
                (Some(Expected::Finished), b'I') => Some(Event::Done(String::new())),
                (Some(Expected::Finished), b's') => Some(Event::Paused),
                (Some(Expected::Unnoticed), b'Z') => {
                    self.expected.pop_front();
                    continue;
                }
                (Some(Expected::Ready), b'Z') => {
                    self.transaction = match fields.byte()? {
                        b'I' => Transaction::None,
                        b'T' => Transaction::Open,
                        b'E' => Transaction::Failed,
                        _ => return broken("it's in no kind of transaction"),
                    };
                    fields.end()?;
                    self.expected.pop_front();
                    return Ok(Event::Ready(self.transaction));
                }
                (Some(Expected::Finished), b'G' | b'H' | b'W') => return broken("it wants to copy something, which nobody has asked for"),
                _ => return broken(format!("a message of the kind `{}` comes at the wrong time", char::from(kind).escape_default())),
            };
            fields.end()?;
            self.expected.pop_front();
            if let Some(event) = event {
                return Ok(event);
            }
        }
    }

    /// Reads all results of what was sent together, for small ones. With more bytes than this, it's an error, and the connection is over.
    pub async fn tables(&mut self, most_bytes: usize) -> Result<Vec<Table>> {
        let (mut tables, mut bytes, mut failed) = (vec![], 0, None);
        loop {
            match self.next().await {
                Ok(Event::Columns(columns)) => tables.push(Table { columns, rows: vec![] }),
                Ok(Event::Rows(rows)) => {
                    bytes += rows.bytes().len();
                    if bytes > most_bytes {
                        self.is_over = true;
                        return Err(Error::TooLarge { bytes, limit: most_bytes });
                    }
                    let table: &mut Table = tables.last_mut().expect("the columns come first");
                    for row in rows.iter() {
                        table.rows.push(row.inspect_err(|_| self.is_over = true)?.into_iter().map(|value| value.map(<[u8]>::to_vec)).collect());
                    }
                }
                Ok(Event::Done(_) | Event::Paused) => {}
                Ok(Event::Ready(_)) => return failed.map_or(Ok(tables), Err),
                // The connection can be used again once the rest is read.
                Err(error) if !self.is_over => failed = Some(error),
                Err(error) => return Err(failed.unwrap_or(error)),
            }
        }
    }

    /// For cancelling what runs, also while somebody else waits for it.
    pub fn canceller(&self) -> Canceller {
        Canceller::new(self.route.clone(), self.session.process, self.session.key.clone())
    }

    /// Closes it once the server has answered everything, but waits at most so long for that.
    pub async fn close_after(mut self, most: Duration) {
        // After a query that was stopped, the first answer is an error, and others can follow.
        _ = timeout(most, async {
            while !self.is_idle() && !self.is_over {
                _ = self.next().await;
            }
        }).await;
        self.close().await;
    }

    /// Tells the server that we're done. Without this, it only notices that the connection is gone.
    pub async fn close(mut self) {
        write(self.wire.outgoing(), b'X', |_| {});
        // Nobody needs an answer, so it isn't worth waiting for a server that doesn't take it.
        _ = timeout(Duration::from_secs(1), async {
            self.wire.flush().await;
            self.wire.into_stream().shutdown().await
        }).await;
    }
}

/// `columns` is the name of a variable everywhere else.
fn columns_of(fields: Fields) -> Result<Vec<Column>> {
    columns(fields)
}
