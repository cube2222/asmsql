//! Runs whole queries, and compares the results with DuckDB's.

mod common;
mod expressions;
mod memory;
mod parquet;
mod parquet_writer;
mod random_files;
mod random_snappy;
mod real_files;
mod s3;
mod s3_server;
mod slow_storage;
mod text;
