//! What happens if a file is broken, see [`extension::reading`]. These are the same functions for the errors of the engine.

use crate::Result;
pub use extension::{broken, fail, require};

pub fn catch<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    Ok(extension::catch(|| Ok(run()?))?)
}

pub fn reading<T>(place: impl FnOnce() -> String, read: impl FnOnce() -> Result<T>) -> Result<T> {
    Ok(extension::reading(place, || Ok(read()?))?)
}
