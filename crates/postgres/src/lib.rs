//! Reads tables from PostgreSQL. There are two layers.
//!
//! **The protocol** knows nothing about our engine, and only passes on what a server sends:
//!
//! - [`Settings`] come from a URL, and from all other places where `psql` looks as well.
//! - [`Server`] connects, with as few round trips as possible. With a [`Memory`], the next call of a program knows how a server lets us in.
//! - [`Connection`] sends queries, several at once if that's possible, and returns [`Rows`] as whole buffers.
//! - [`Canceller`] stops what a connection does.
//!
//! **Tables** are made of that:
//!
//! - [`catalog`] is what the server knows about them, and [`types`] says which of our types a column gets.
//! - [`conditions`] makes SQL of what a query knows about the rows that it needs.
//! - [`groups`] lets the server make groups and totals for each range of pages.
//! - [`scan`] reads a table in ranges of pages, over several connections that all see the same data. What comes back are parts.
//! - [`read`] goes through a part, and makes columns of it with [`kernels`] that are generated for exactly these.
//!
//! **For the engine,** [`Postgres`] is a kind of source, and [`RemoteTable`] is one of its tables.
//!
//! **A server isn't trusted more than a file.** Whatever it sends, the result is an error at worst, and never takes more memory than a limit. **Passwords never show up anywhere,** see
//! [`Secret`].

mod cancel;
pub mod catalog;
pub mod conditions;
mod connection;
mod convert;
mod environment;
mod error;
pub mod groups;
pub mod kernels;
mod login;
mod memory;
mod messages;
pub mod read;
mod route;
mod rows;
pub mod scan;
mod secret;
mod server;
pub mod settings;
mod source;
mod stream;
mod table;
mod tls;
pub mod types;
mod wire;

pub use cancel::Canceller;
pub use connection::{Connection, Event, Parameter, Query, Session, Table, Transaction};
pub use environment::Environment;
pub use error::{Error, Result, ServerError};
pub use memory::Memory;
pub use messages::{Column, Format};
pub use rows::{Rows, SLACK};
pub use secret::Secret;
pub use server::Server;
pub use settings::Settings;
pub use source::Postgres;
pub use table::RemoteTable;
