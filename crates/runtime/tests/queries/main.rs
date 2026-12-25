//! Runs whole queries, and compares the results with DuckDB's.

mod common;
mod csv;
mod expressions;
mod functions;
mod grouping_sets;
mod join_order;
mod joins;
mod json;
mod json_values;
mod lines;
mod memory;
mod orders;
mod parquet;
mod parquet_writer;
mod random_files;
mod random_snappy;
mod random_zstd;
mod real_files;
mod s3;
mod s3_server;
mod sets;
mod slow_storage;
mod subqueries;
mod text;
mod tpcds;
mod windows;
