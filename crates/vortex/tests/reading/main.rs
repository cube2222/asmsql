//! Reads whole files, and compares them with what others read from them.
//!
//! It's a single program, because one for each file would have the whole engine in it again, and would be linked again after each change. Only [broken files](../broken/main.rs) have one of their own,
//! because they are always read without debug assertions.

#[path = "../common/mod.rs"]
mod common;
mod conditions;
mod files;
#[path = "../../src/flat.rs"]
#[allow(dead_code)]
mod flat;
#[path = "../broken/handmade.rs"]
#[allow(dead_code)]
mod handmade;
#[path = "../broken/model.rs"]
#[allow(dead_code)]
mod model;
mod pieces;
mod queries;
