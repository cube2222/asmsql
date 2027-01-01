use std::{fmt, io};

/// None of these has a password in it.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Something in the URL, a variable or a file is wrong.
    #[error("{0}")]
    Settings(String),
    /// No server has answered, or none of them is the right one. Has a reason for each address.
    #[error("there's no connection to PostgreSQL: {0}")]
    NotConnected(String),
    /// There's a server, but we can't log in. If it's the server that says no, that's an [`Error::Server`].
    #[error("can't log in to PostgreSQL: {0}")]
    Login(String),
    #[error("{0}")]
    Server(Box<ServerError>),
    /// The server has sent something that makes no sense. The connection can't be used anymore.
    #[error("the server doesn't speak the protocol of PostgreSQL as it should: {0}")]
    Broken(String),
    #[error("the connection to PostgreSQL broke: {0}")]
    Lost(io::Error),
    #[error("a row or a message of PostgreSQL has {bytes} bytes, and the limit is {limit}")]
    TooLarge { bytes: usize, limit: usize },
    /// A table isn't there, or can't be read.
    #[error("{0}")]
    Table(String),
    /// A value can't be read. The connection is still fine.
    #[error("{0}")]
    Value(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn broken<T>(what: impl Into<String>) -> Result<T> {
    Err(Error::Broken(what.into()))
}

/// What a server says about something that went wrong, or a hint that it gives on the way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerError {
    /// `ERROR`, `FATAL`, `PANIC`, or something less serious such as `WARNING`. Always in English.
    pub severity: String,
    /// Five characters that stand for the reason, such as `42P01` for a table that isn't there.
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
    /// Where in the query, as a number of characters from 1 on.
    pub position: Option<usize>,
    /// Which functions and so on it was in.
    pub context: Option<String>,
    pub schema: Option<String>,
    pub table: Option<String>,
    pub column: Option<String>,
    pub data_type: Option<String>,
    pub constraint: Option<String>,
}

impl ServerError {
    /// The connection is over after these.
    pub fn is_fatal(&self) -> bool {
        matches!(&self.severity[..], "FATAL" | "PANIC")
    }

    /// What to do about it, if the message alone doesn't say that.
    fn explanation(&self) -> Option<&'static str> {
        match &self.message[..] {
            message if message.ends_with("due to conflict with recovery") => Some(
                "This server is a standby. It had to take over a change of the main server, and couldn't wait until the query is over. Trying again can help, and so does `hot_standby_feedback = on` or a longer \
                `max_standby_streaming_delay` there",
            ),
            "transaction blocks not allowed in statement pooling mode" => Some("That's PgBouncer, with `pool_mode = statement`. We need a transaction to see the same data in all tables, so it has to be `transaction` or `session`"),
            "query_wait_timeout" => Some("That's PgBouncer, where all connections to this database were in use for too long. Each attached database needs one of its own, even if several are the same"),
            _ => None,
        }
    }

    /// Somebody has cancelled the query, or it has reached a limit for its time.
    pub fn is_cancelled(&self) -> bool {
        self.code == "57014"
    }
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "PostgreSQL says: {} ({})", self.message, self.code)?;
        if let Some(explanation) = self.explanation() {
            write!(f, "\n{explanation}")?;
        }
        for (name, text) in [("Detail", &self.detail), ("Hint", &self.hint), ("Context", &self.context)] {
            if let Some(text) = text {
                write!(f, "\n{name}: {text}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standby_cancels_a_query() {
        let error = |message: &str| ServerError { code: "40001".into(), message: message.into(), detail: Some("User query might have needed to see row versions that must be removed.".into()), ..Default::default() }.to_string();
        let text = error("canceling statement due to conflict with recovery");
        assert!(text.contains("This server is a standby") && text.contains("`max_standby_streaming_delay` there\nDetail: User query"), "{text}");
        assert!(error("query_wait_timeout").contains("That's PgBouncer"));
        assert!(!error("could not serialize access due to concurrent update").contains("standby"));
    }
}
