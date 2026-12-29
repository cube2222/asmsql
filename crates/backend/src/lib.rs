//! Turns ARM64 instructions over virtual registers into machine code.
//!
//! ```text
//! Builder → Function (virtual registers) → allocate → Allocated (physical registers) → jit → Kernel
//! ```
//!
//! Both kinds of functions can also be printed, and run in an interpreter. This crate knows nothing
//! about queries or files.

mod allocate;
mod encode;
pub mod floats;
mod func;
mod inst;
mod interpret;
mod jit;
mod operand;
mod rare;
#[cfg(test)]
mod tests;

pub use allocate::{Allocated, Pool};
pub use func::{Argument, Block, Builder, Code, Function, Val, Var};
pub use inst::{Inst, Output, aes_round};
pub use jit::Kernel;
pub use operand::*;
pub use rare::RareLanes;
