//! Reads [Vortex](https://docs.vortex.dev/specs/file-format) files. What's in them is in our [notes](../../../docs/research/20261230-vortex.md), and how they are read in the
//! [page about it](../../../docs/architecture/vortex.md).
//!
//! ```text
//! VortexFormat        everything that the engine asks: opening files, tables, parts for threads, and batches
//! VortexFile::open    footer, schema and layout → what can be read, and where it is
//! needed_rows         statistics and zones → which rows can match the conditions of a query
//! VortexFile::read    the segments for some rows of some columns
//! Scan                segment → tree of encodings → chains for kernels, once for all threads
//! Batches             chains → batches, as generated code reads them
//! ```
//!
//! Files can come from somebody that nobody trusts. Only the module that calls [kernels] has unsafe code, and it checks everything that they rely on. The [format] only promises the engine that batches are as they say. So a broken file is an error at worst.

#![deny(unsafe_code)]

mod array;
mod batch;
mod bits;
mod conditions;
mod file;
mod flat;
mod format;
mod kernels;
mod layout;
mod list_columns;
mod numbers;
mod packed;
mod patterns;
mod proto;
#[cfg(test)]
mod random_chains;
#[cfg(test)]
mod random_lists;
#[cfg(test)]
mod random_texts;
mod scan;
mod statistics;
mod text_columns;
mod texts;
mod types;
mod values;

pub use batch::{Batch, Spaces};
pub use conditions::Conditions;
pub use file::{Fetched, Needed, VortexFile};
pub use format::VortexFormat;
pub use patterns::Pattern;
pub use scan::{Batches, PART, Scan, SharedPieces};
pub use statistics::{Limit, LimitValue, Statistics};
