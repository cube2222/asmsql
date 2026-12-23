//! Hand-written versions of a few queries, to estimate how fast generated code could be.
//!
//! Kernels are specialized the way a JIT would specialize them. Const generics stand in for
//! values that would be known when generating code, such as bit widths and step sizes.

pub mod datafusion;
pub mod decode;
pub mod duck;
pub mod filter;
pub mod group;
pub mod loops;
pub mod par;
pub mod parquet;
pub mod snappy;
pub mod strings;
