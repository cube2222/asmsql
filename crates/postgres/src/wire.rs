//! Bytes in both directions, and where a message starts and ends.

use crate::{
    Error, Result,
    messages::{Fields, HEADER, header},
    rows::{Buffers, Rows, SLACK},
    stream::Stream,
};
use std::{future::poll_fn, io, ops::Range, pin::Pin, task::{Context, Poll, ready}, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite, ReadBuf}, time::{Instant, timeout_at}};

/// How long the first row of a buffer waits for others. If a server only sends a few of them now and then, whoever wants them shouldn't have to wait for hundreds of KB.
const LINGER: Duration = Duration::from_millis(10);

/// No message is longer, apart from rows. A result can have 1,664 columns with names of up to 63 bytes.
const LONGEST: usize = 1 << 20;

/// PostgreSQL has no longer ones.
const LONGEST_ROW: usize = 1 << 30;

pub struct Wire {
    stream: Stream,
    /// What has to be sent, and how much of it is already. It goes out while we wait for the next bytes, so that a server that sends a lot never waits for us while we wait for it.
    outgoing: Vec<u8>,
    sent: usize,
    /// If sending has failed. The server may have said why before it closed the connection, so that's read first.
    failed: Option<io::Error>,
    incoming: Vec<u8>,
    /// What has arrived, and wasn't read yet.
    unread: Range<usize>,
    /// How many bytes at the start of that are whole rows, how many rows these are, and how long the first of them waits at most.
    rows: usize,
    count: usize,
    until: Option<Instant>,
    buffers: Buffers,
    /// No row may be longer.
    longest_row: usize,
}

/// How many bytes at the start are rows with so many values, and how many rows these are. It stops at anything else, and possibly before the last one, so whoever calls this still has to look at what comes then.
fn whole_rows(bytes: &[u8], columns: usize, longest: usize) -> (usize, usize) {
    let (mut at, mut count) = (0, 0);
    while let Some(start) = bytes[at..].first_chunk::<8>() {
        // One byte for the kind, four with the length of what comes after that byte, and two with the number of values.
        let start = u64::from_be_bytes(*start);
        let len = (start >> 24) as u32 as usize + 1;
        if start >> 56 != b'D' as u64 || (start >> 8) as u16 as usize != columns || len < HEADER + 2 || len > longest.min(bytes.len() - at) {
            break;
        }
        (at, count) = (at + len, count + 1);
    }
    (at, count)
}

/// What comes next.
pub enum Next {
    Rows(Rows),
    /// The kind of another message. What's in it is there until the next one is read.
    Message(u8, Range<usize>),
}

impl Wire {
    pub fn new(stream: Stream) -> Wire {
        let buffers = Buffers::default();
        Wire { stream, outgoing: vec![], sent: 0, failed: None, incoming: buffers.take(0), unread: 0..0, rows: 0, count: 0, until: None, buffers, longest_row: LONGEST_ROW }
    }

    pub fn set_longest_row(&mut self, bytes: usize) {
        self.longest_row = bytes;
    }

    /// How many bytes fit into the buffer.
    fn room(&self) -> usize {
        self.incoming.len() - SLACK
    }

    /// What's added here is sent with whatever is waited for next.
    pub fn outgoing(&mut self) -> &mut Vec<u8> {
        &mut self.outgoing
    }

    pub fn fields(&self, range: Range<usize>) -> Fields<'_> {
        Fields(&self.incoming[range])
    }

    /// Sends everything. If the server doesn't take it, because it's sending something itself, that's read meanwhile. Without any room left for that, the rest is sent later. If the
    /// connection breaks, whoever reads next gets to know.
    pub async fn flush(&mut self) {
        poll_fn(|cx| loop {
            if self.poll_send(cx).is_ready() || self.unread.end == self.room() {
                return Poll::Ready(());
            }
            if let Err(Error::Lost(error)) = ready!(self.poll_receive(cx)) {
                self.failed = Some(error);
            }
        }).await
    }

    /// The next message, or rows of a result with this many columns. Rows are passed on once there are enough of them, once something else comes, or after a short while.
    ///
    /// Whoever drops this before it's done can call it again.
    pub async fn next(&mut self, columns: Option<usize>) -> Result<Next> {
        loop {
            if let Some(columns) = columns {
                let (bytes, count) = whole_rows(&self.incoming[self.unread.start + self.rows..self.unread.end], columns, self.longest_row);
                (self.rows, self.count) = (self.rows + bytes, self.count + count);
            }
            let left = &self.incoming[self.unread.start + self.rows..self.unread.end];
            let needed = match header(left)? {
                Some((b'D', len)) if let Some(columns) = columns => {
                    if len > self.longest_row {
                        return Err(Error::TooLarge { bytes: len, limit: self.longest_row });
                    }
                    if len <= left.len() {
                        if left.get(HEADER..HEADER + 2) != Some(&(columns as u16).to_be_bytes()) || len < HEADER + 2 {
                            return Err(Error::Broken("a row has another number of values than there are columns".into()));
                        }
                        (self.rows, self.count) = (self.rows + len, self.count + 1);
                        continue;
                    }
                    len
                }
                Some(_) if self.count > 0 => return Ok(Next::Rows(self.take_rows())),
                Some((kind, len)) => {
                    if len > LONGEST {
                        return Err(Error::TooLarge { bytes: len, limit: LONGEST });
                    }
                    if len <= left.len() {
                        let start = self.unread.start;
                        self.unread.start += len;
                        return Ok(Next::Message(kind, start + HEADER..start + len));
                    }
                    len
                }
                None => HEADER,
            };
            if self.count == 0 {
                self.make_room(needed);
                self.receive().await?;
                continue;
            }
            if self.unread.end == self.room() {
                return Ok(Next::Rows(self.take_rows()));
            }
            let until = *self.until.get_or_insert_with(|| Instant::now() + LINGER);
            match timeout_at(until, self.receive()).await {
                Ok(received) => received?,
                Err(_) => return Ok(Next::Rows(self.take_rows())),
            }
        }
    }

    /// Passes on the buffer with all whole rows. What comes after them goes to another one.
    fn take_rows(&mut self) -> Rows {
        let range = self.unread.start..self.unread.start + self.rows;
        let rest = range.end..self.unread.end;
        let mut next = self.buffers.take(rest.len());
        next[..rest.len()].copy_from_slice(&self.incoming[rest.clone()]);
        self.unread = 0..rest.len();
        let count = std::mem::take(&mut self.count);
        assert!(range.end + SLACK <= self.incoming.len(), "somebody relies on this");
        (self.rows, self.until) = (0, None);
        Rows { buffer: std::mem::replace(&mut self.incoming, next), range, count, buffers: self.buffers.clone() }
    }

    /// Makes sure that there's room for more of a message with this many bytes. The server says how long it is, so memory for it is only taken once most of what's there is used.
    fn make_room(&mut self, needed: usize) {
        if self.unread.is_empty() {
            self.unread = 0..0;
        }
        if self.unread.start > 0 && self.unread.start + needed > self.room() {
            self.incoming.copy_within(self.unread.clone(), 0);
            self.unread = 0..self.unread.len();
        }
        if self.unread.end == self.room() {
            self.incoming.resize(needed.min(2 * self.room()) + SLACK, 0);
        }
    }

    /// Waits until the server has sent anything that nobody has read yet, and leaves it there.
    pub async fn arrival(&mut self) -> Result<()> {
        if self.unread.is_empty() {
            self.make_room(HEADER);
            self.receive().await?;
        }
        Ok(())
    }

    /// Waits for more bytes.
    async fn receive(&mut self) -> Result<()> {
        poll_fn(|cx| {
            _ = self.poll_send(cx);
            self.poll_receive(cx)
        }).await
    }

    /// Ready if there's nothing left to send, or if that has failed.
    fn poll_send(&mut self, cx: &mut Context) -> Poll<()> {
        while self.sent < self.outgoing.len() && self.failed.is_none() {
            match ready!(Pin::new(&mut self.stream).poll_write(cx, &self.outgoing[self.sent..])) {
                Ok(count) if count > 0 => self.sent += count,
                Ok(_) => self.failed = Some(io::ErrorKind::WriteZero.into()),
                Err(error) => self.failed = Some(error),
            }
        }
        if self.failed.is_none() && let Err(error) = ready!(Pin::new(&mut self.stream).poll_flush(cx)) {
            self.failed = Some(error);
        }
        self.outgoing.clear();
        self.sent = 0;
        Poll::Ready(())
    }

    fn poll_receive(&mut self, cx: &mut Context) -> Poll<Result<()>> {
        let room = self.room();
        let mut buffer = ReadBuf::new(&mut self.incoming[self.unread.end..room]);
        let result = ready!(Pin::new(&mut self.stream).poll_read(cx, &mut buffer));
        let count = buffer.filled().len();
        self.unread.end += count;
        Poll::Ready(match result {
            Ok(()) if count > 0 => Ok(()),
            Ok(()) => Err(Error::Lost(self.failed.take().unwrap_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "the server has closed it")))),
            Err(error) => Err(Error::Lost(self.failed.take().unwrap_or(error))),
        })
    }

    pub fn into_stream(self) -> Stream {
        self.stream
    }
}
