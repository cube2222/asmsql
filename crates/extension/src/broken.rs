//! What happens if a file is broken.
//!
//! Everything that a file says about itself can be wrong, so it's checked before anything relies on it. That goes for each position and size that generated code gets, because it doesn't check
//! them again. If a check fails, reading ends with a panic, because that costs nothing where files are fine, and there's nothing to clean up. The query gets an error that says which file it was,
//! and which column.
//!
//! Crates that read files should be compiled with `overflow-checks`, so that a size that's far too large never becomes a small one.

use crate::{Error, Result};
use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};

/// Ends everything up to the next [`catch`] or [`reading`] with an error. For where errors are so rare that nobody should have to pass them on.
#[cold]
#[inline(never)]
pub fn fail(error: impl Into<Error>) -> ! {
    // Unlike for other panics, nothing is printed.
    resume_unwind(Box::new(Failed(error.into())))
}

struct Failed(Error);

/// Stops reading a file.
#[cold]
#[inline(never)]
pub fn broken(what: &str) -> ! {
    fail(Error::Unreadable(what.into()))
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
        Err(panic) => Error::Unreadable(format!("the file is broken: {}", reason(message(&*panic)))),
    }));
    result.map_err(|error| if let Error::Unreadable(what) = error { Error::Unreadable(format!("{}: {what}", place())) } else { error })
}

/// What a panic means for whoever has the file. The details are only about our code, and they're printed when it happens.
fn reason(message: &str) -> &str {
    match message {
        _ if message.starts_with("range ") || message.starts_with("slice index") || message.contains("out of range for slice") => "something in it is shorter than the file says",
        _ if message.starts_with("index out of bounds") || message.contains("on a `None` value") => "it refers to something that isn't there",
        _ if message.starts_with("attempt to ") || message.starts_with("capacity overflow") => "a size or a number in it is far too large, or negative",
        other => other,
    }
}

fn message(panic: &(dyn Any + Send)) -> &str {
    let message = panic.downcast_ref::<String>().map(|message| &message[..]);
    message.or(panic.downcast_ref::<&str>().copied()).unwrap_or("unknown reason")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panics_have_a_reason() {
        let numbers = std::hint::black_box(vec![1, 2, 3]);
        let error = |read: &dyn Fn() -> usize| reading(|| "x.parquet".into(), || Ok(read())).unwrap_err().to_string();
        assert_eq!(error(&|| numbers[..numbers[2] + 6].len()), "x.parquet: the file is broken: something in it is shorter than the file says");
        assert_eq!(error(&|| numbers[numbers[2]]), "x.parquet: the file is broken: it refers to something that isn't there");
        assert_eq!(error(&|| numbers[0] / (numbers[1] - 2)), "x.parquet: the file is broken: a size or a number in it is far too large, or negative");
        assert_eq!(error(&|| panic!("what {}", 5)), "x.parquet: the file is broken: what 5");
        assert_eq!(error(&|| broken("too short")), "x.parquet: too short");
    }
}
