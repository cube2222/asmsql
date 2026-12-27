//! Runs whole queries, and compares the results with DuckDB's.

mod by_hand;
// The other test program needs more of it.
#[allow(dead_code)]
mod changes;
mod common;
mod csv;
mod expressions;
mod functions;
mod grouping_sets;
#[path = "../broken/handmade.rs"]
#[allow(dead_code)]
mod handmade;
mod join_order;
mod joins;
mod json;
mod json_values;
mod lines;
mod lists;
mod memory;
mod needed_rows;
mod once;
mod orders;
mod parquet;
mod parquet_writer;
mod random_columns;
mod random_files;
mod random_lists;
mod random_snappy;
mod random_zstd;
mod real_files;
mod reader_memory;
mod record;
mod recursion;
mod s3;
mod s3_server;
mod sets;
mod slow_storage;
mod string_agg;
mod subqueries;
mod text;
mod tpcds;
mod windows;
