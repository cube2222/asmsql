//! Generates the kernels. They only see addresses, so whoever calls them has to check everything.

pub mod copy;
pub mod deflate;
pub mod snappy;
pub mod zstd;
