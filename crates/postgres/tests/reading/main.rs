//! Everything about reading from PostgreSQL that can run next to each other in one process.
//!
//! It's a single program, because one for each file would have the whole engine with its debug information in it again, and would be linked again after each change.

#[path = "../common/mod.rs"]
mod common;
mod data;

mod attached;
mod changing;
mod conditions;
mod encryption;
mod groups;
mod helping;
mod kernels;
mod remembering;
mod servers;
mod settings;
mod statements;
mod tables;
