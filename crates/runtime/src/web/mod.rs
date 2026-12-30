//! Requests over HTTP, for files on [S3](crate::s3) and on [other servers](files).
//!
//! How many of them run at once goes by their size. One that takes unusually long is sent a second time, and one that fails is tried again.

pub mod connections;
pub mod files;
pub mod messages;
pub mod pace;
pub mod requests;

use bytes::Bytes;
use connections::Connections;
use http::{Request, Response};
use messages::{Connection, Length};
use pace::{Limit, Usual};
use std::{
    error,
    hash::{BuildHasher, RandomState},
    io,
    sync::Arc,
    time::Duration,
};
use tokio::{sync::SemaphorePermit, time::sleep};

/// How often to try a request in total, and how long to wait in between: a random time up to a limit
/// that doubles every time. So all attempts together take up to about 20 seconds.
const ATTEMPTS: u32 = 10;
const FIRST_WAIT: Duration = Duration::from_millis(50);
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// More than any answer needs that isn't a file or a list.
pub const SMALL_BODY: usize = 1 << 20;

/// What's known about how fast a server answers, and how much it gets to do at once.
pub struct Traffic {
    limit: Limit,
    /// How long it takes until a response starts, and how long the longest pause in it is.
    latency: Usual,
    pause: Usual,
    /// How long to wait for the next bytes at most.
    patience: Duration,
}

/// A response whose body wasn't read yet.
pub struct Answer {
    connections: Arc<Connections>,
    pub connection: Connection,
    pub response: Response<Length>,
}

/// Why a request failed.
pub struct Failure {
    pub error: io::Error,
    /// Whether trying again could help.
    pub temporary: bool,
    /// Whether the server said that it can't answer right now.
    pub overloaded: bool,
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        // One that's too large will be the next time, too.
        Failure { temporary: error.kind() != io::ErrorKind::FileTooLarge, error, overloaded: false }
    }
}

pub fn permanent(error: impl Into<Box<dyn error::Error + Send + Sync>>) -> Failure {
    Failure { error: io::Error::other(error), temporary: false, overloaded: false }
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.response.headers().get(name)?.to_str().ok()
    }

    /// The whole body, or an error if it's larger than this.
    pub async fn body(&mut self, most: usize) -> io::Result<Vec<u8>> {
        self.connection.body(*self.response.body(), most).await
    }

    /// Reads what nobody needs, so that the connection can be used again. If it's too much for that, opening another one is faster.
    pub async fn leave_out(mut self) {
        if self.body(SMALL_BODY).await.is_ok() {
            self.connections.put_back(self.connection);
        }
    }
}

impl Traffic {
    pub fn new(limit: Limit, patience: Duration) -> Traffic {
        let latency = Usual::new(Duration::from_millis(100), Duration::from_millis(80));
        let pause = Usual::new(Duration::from_millis(50), Duration::from_millis(40));
        Traffic { limit, latency, pause, patience }
    }

    /// Waits until a request for so many bytes may start.
    pub async fn permit(&self, bytes: usize) -> SemaphorePermit<'_> {
        self.limit.acquire(bytes).await
    }

    /// Sends a request, and returns once the response starts. If that one pauses for long later on, it's an error. When data gets lost, it takes at least 200 ms until a server sends it
    /// again, and continuing with another request is faster.
    pub async fn send(&self, connections: &Arc<Connections>, request: &Request<Bytes>, can_repeat: bool) -> io::Result<Answer> {
        let (mut connection, response) = if can_repeat { self.latency.race(|| connections.send(request)).await? } else { connections.send(request).await? };
        connection.longest_pause = self.pause.limit().unwrap_or(self.patience);
        Ok(Answer { connections: connections.clone(), connection, response })
    }

    /// To be called after reading the body, with the result of that.
    pub fn finish<T>(&self, answer: Answer, received: io::Result<T>) -> Result<T, Failure> {
        match &received {
            Ok(_) => {
                self.pause.record(answer.connection.paused);
                answer.connections.put_back(answer.connection);
            }
            Err(error) if error.kind() == io::ErrorKind::TimedOut => self.pause.count_unusual(),
            Err(_) => {}
        }
        Ok(received?)
    }
}

#[derive(Default)]
pub struct Retries(u32);

impl Retries {
    /// Waits until it's time for another attempt, or returns the error if there's no point in one.
    pub async fn after(&mut self, failure: Failure) -> io::Result<()> {
        self.0 += 1;
        if !failure.temporary || self.0 == ATTEMPTS {
            return Err(failure.error);
        }
        let longest = match self.0 {
            // The server is fine, it was only this connection.
            1 if !failure.overloaded => Duration::ZERO,
            failures => LONGEST_WAIT.min(FIRST_WAIT * 2u32.pow(failures - 1)),
        };
        // Every `RandomState` has different keys.
        let random = RandomState::new().hash_one(()) as f64 / u64::MAX as f64;
        sleep(longest.mul_f64(random)).await;
        Ok(())
    }
}
