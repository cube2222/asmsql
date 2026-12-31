//! The protocol of PostgreSQL, from logging in to rows. This knows nothing about our engine, and only passes on what a server sends:
//!
//! - [`Settings`] come from a URL, and from all other places where `psql` looks as well.
//! - [`Server`] connects, with as few round trips as possible.
//! - [`Connection`] sends queries, several at once if that's possible, and returns [`Rows`] as whole buffers. Generated code reads their values later.
//! - [`Canceller`] stops what a connection does.
//!
//! **A server isn't trusted more than a file.** Whatever it sends, the result is an error at worst, and never takes more memory than a limit. **Passwords never show up anywhere,** see
//! [`Secret`].

mod cancel;
mod connection;
mod environment;
mod error;
pub mod kernels;
mod login;
mod messages;
mod route;
mod rows;
mod secret;
mod server;
pub mod settings;
mod stream;
mod tls;
mod wire;

pub use cancel::Canceller;
pub use connection::{Connection, Event, Parameter, Query, Session, Table, Transaction};
pub use environment::Environment;
pub use error::{Error, Result, ServerError};
pub use messages::{Column, Format};
pub use rows::{Rows, SLACK};
pub use secret::Secret;
pub use server::Server;
pub use settings::Settings;
