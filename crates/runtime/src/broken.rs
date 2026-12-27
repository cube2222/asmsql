//! What happens if a file is broken. Everything that a file says about itself can be wrong, so it's checked before anything relies on it. If a
//! check fails, reading ends with a panic, because that costs nothing where files are fine, and there's nothing to clean up. The query gets
//! an error that says which file it was, and which column.

use crate::{Error, Result};
use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};

/// Ends everything up to the next [`catch`] or [`reading`] with an error. For where errors are so rare that nobody should have to pass them on.
#[cold]
#[inline(never)]
pub fn fail(error: Error) -> ! {
    // Unlike for other panics, nothing is printed.
    resume_unwind(Box::new(Failed(error)))
}

struct Failed(Error);

/// Stops reading a file.
#[cold]
#[inline(never)]
pub fn broken(what: &str) -> ! {
    fail(Error::File(what.into()))
}

/// Stops reading a file if this isn't true.
#[inline(always)]
pub fn require(is_fine: bool, what: &str) {
    if !is_fine {
        broken(what);
    }
}

/// Runs something, and returns an error if it ended with [`fail`]. Other panics go on.
pub fn catch<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| match panic.downcast::<Failed>() {
        Ok(failed) => Err(failed.0),
        Err(panic) => resume_unwind(panic),
    })
}

/// Runs something that reads a file. If it's broken or can't be read, the error starts with what `place` returns.
pub fn reading<T>(place: impl FnOnce() -> String, read: impl FnOnce() -> Result<T>) -> Result<T> {
    let result = catch_unwind(AssertUnwindSafe(read)).unwrap_or_else(|panic| Err(match panic.downcast::<Failed>() {
        Ok(failed) => failed.0,
        // Nobody has thought of this one, but it's still the fault of the file.
        Err(panic) => Error::File(format!("the file is broken ({})", message(&*panic))),
    }));
    result.map_err(|error| if let Error::File(what) = error { Error::File(format!("{}: {what}", place())) } else { error })
}

fn message(panic: &(dyn Any + Send)) -> &str {
    let message = panic.downcast_ref::<String>().map(|message| &message[..]);
    message.or(panic.downcast_ref::<&str>().copied()).unwrap_or("unknown reason")
}
