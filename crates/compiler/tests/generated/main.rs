//! Runs all kinds of generated code, and compares it with simple versions.
//!
//! It's a single program, because one for each file would have the whole crate with its debug information in it again, and would be linked again after each change.

mod calculated_like;
mod common;
mod concat;
mod csv;
mod decoders;
mod deflate;
mod finder;
mod intervals;
mod json;
mod json_values;
mod large;
mod levels;
mod lines;
mod lists;
mod moments;
mod pieces;
mod pipelines;
mod planes;
mod snappy;
mod sort;
mod text;
mod zones;
mod zstd;
