//! Reads [Vortex](https://docs.vortex.dev/specs/file-format) files. What's in them is in our [notes](../../../docs/research/20261230-vortex.md), and how they are read in the
//! [design](../../../docs/workdocs/vortex.md).
//!
//! ```text
//! VortexFile::open    footer, schema and layout → what can be read, and where it is
//! VortexFile::read    the segments for some rows of some columns
//! Batches             segment → tree of encodings → decoded values → batches, as generated code reads them
//! ```
//!
//! So far, everything is decoded in the simplest way. Files can come from somebody that nobody trusts, and there's no unsafe code in here, so a broken one is an error at worst.

#![forbid(unsafe_code)]

mod array;
mod batch;
mod file;
mod flat;
mod layout;
mod packed;
mod proto;
mod statistics;
mod texts;
mod types;
mod values;

pub use batch::Batch;
pub use file::{Batches, Fetched, VortexFile};
pub use statistics::{Limit, LimitValue, Statistics};
