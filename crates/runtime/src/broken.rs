//! What happens if a file is broken, see [`extension::reading`]. This is the same for the errors of the engine.

use crate::Result;
pub use extension::fail;

pub fn catch<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    Ok(extension::catch(|| Ok(run()?))?)
}
