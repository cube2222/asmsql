//! Generates the kernels. They only see addresses, so whoever calls them has to check everything.

pub mod copy;
pub mod decode;
pub mod decode_text;
pub mod deflate;
pub mod division;
pub mod intervals;
pub mod large;
pub mod levels;
pub mod lines;
pub mod lists;
pub mod snappy;
pub mod texts;
pub mod uuid;
pub mod zones;
pub mod zstd;
