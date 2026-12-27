//! What happens if a file is broken. Everything that a file says about itself can be wrong, so it's checked before anything relies on it. If a
//! check fails, reading ends with a panic, because that costs nothing where files are fine, and there's nothing to clean up. The query gets
//! an error that says which file it was, and which column.

use crate::{Error, Result};
use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};

/// What's wrong with a file.
struct Broken(String);

/// Stops reading a file.
#[cold]
#[inline(never)]
pub fn broken(what: &str) -> ! {
    // This way, nothing is printed.
    resume_unwind(Box::new(Broken(what.into())))
}

/// Stops reading a file if this isn't true.
#[inline(always)]
pub fn require(is_fine: bool, what: &str) {
    if !is_fine {
        broken(what);
    }
}

/// Runs something that reads a file. If it's broken or can't be read, the error starts with what `place` returns.
pub fn reading<T>(place: impl FnOnce() -> String, read: impl FnOnce() -> Result<T>) -> Result<T> {
    let result = catch_unwind(AssertUnwindSafe(read)).unwrap_or_else(|panic| Err(Error::File(description(&*panic))));
    result.map_err(|error| if let Error::File(what) = error { Error::File(format!("{}: {what}", place())) } else { error })
}

fn description(panic: &(dyn Any + Send)) -> String {
    if let Some(Broken(what)) = panic.downcast_ref() {
        return what.clone();
    }
    // Nobody has thought of this one, but it's still the fault of the file.
    let message = panic.downcast_ref::<String>().map(|message| &message[..]).or(panic.downcast_ref::<&str>().copied());
    format!("the file is broken ({})", message.unwrap_or("unknown reason"))
}
