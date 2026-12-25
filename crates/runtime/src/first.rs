//! Finds out when a query has the first rows of a table, for a `LIMIT` without an order.
//!
//! Threads work on several morsels at once, so there can be enough rows long before it's known which ones come first. A
//! row is only certain to be in the result once all morsels before its own are done.

use crate::{Error, schedule::Stop};
use std::sync::Mutex;

pub struct FirstRows<'a> {
    /// How many rows the query needs.
    needed: usize,
    stop: &'a Stop,
    progress: Mutex<Progress>,
}

struct Progress {
    /// What was found so far, by the number of the morsel.
    morsels: Vec<Found>,
    /// How many of the first morsels are done, and how many rows they have together.
    done: usize,
    before: usize,
    /// See [`Stop::end_at`].
    end: usize,
    /// The first row that fails, by its morsel, which has all rows before that one.
    failed: Option<(usize, Error)>,
}

#[derive(Clone, Default)]
struct Found {
    rows: usize,
    is_done: bool,
}

impl<'a> FirstRows<'a> {
    pub fn new(needed: usize, stop: &'a Stop) -> Self {
        let progress = Progress { morsels: vec![], done: 0, before: 0, end: usize::MAX, failed: None };
        FirstRows { needed, stop, progress: Mutex::new(progress) }
    }

    /// Adds the next rows of a morsel.
    pub fn add(&self, morsel: usize, rows: usize) {
        self.update(morsel, |progress| progress.morsels[morsel].rows += rows);
    }

    pub fn end_morsel(&self, morsel: usize) {
        self.update(morsel, |progress| progress.morsels[morsel].is_done = true);
    }

    /// The next row of a morsel can't be calculated. That only matters if there aren't enough rows before it, and either way,
    /// none after it are needed.
    pub fn fail(&self, morsel: usize, error: Error) {
        self.update(morsel, |progress| {
            progress.end = progress.end.min(morsel);
            if progress.failed.as_ref().is_none_or(|(earlier, _)| morsel < *earlier) {
                progress.failed = Some((morsel, error));
            }
        });
    }

    fn update(&self, morsel: usize, change: impl FnOnce(&mut Progress)) {
        let progress = &mut *self.progress.lock().unwrap();
        if progress.morsels.len() <= morsel {
            progress.morsels.resize(morsel + 1, Found::default());
        }
        change(progress);
        while let Some(Found { rows, is_done: true }) = progress.morsels.get(progress.done) {
            progress.before += rows;
            progress.done += 1;
        }
        // There can only be more rows than these, so nothing after them is needed.
        let mut rows = progress.before;
        let is_enough = |found: &Found| {
            rows += found.rows;
            rows >= self.needed
        };
        if let Some(last) = progress.morsels[progress.done..].iter().position(is_enough) {
            progress.end = progress.end.min(progress.done + last);
        }
        self.stop.end_at(progress.end);
        if progress.done >= progress.end {
            self.stop.enough();
        }
    }

    /// Once nothing more is needed: the error of a row that is.
    pub fn error(&self) -> Option<Error> {
        let progress = &mut *self.progress.lock().unwrap();
        let (morsel, error) = progress.failed.take()?;
        let before: usize = progress.morsels[..=morsel].iter().map(|found| found.rows).sum();
        (before < self.needed).then_some(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::Cancel;

    #[test]
    fn rows_count_once_everything_before_them_is_done() {
        let stop = Stop::new(&Cancel::new());
        let first = FirstRows::new(10, &stop);
        first.add(2, 10);
        assert!(stop.needs(1) && !stop.needs(2) && !stop.is_stopped());
        first.add(1, 4);
        first.end_morsel(0);
        assert!(stop.needs(1) && !stop.is_stopped());
        // The first 10 are in the first three morsels.
        first.end_morsel(1);
        assert!(stop.is_stopped());
    }

    #[test]
    fn the_next_table_goes_on_with_the_numbers() {
        let stop = Stop::new(&Cancel::new());
        let first = FirstRows::new(10, &stop);
        for number in [stop.start_morsel(0), stop.start_morsel(1)] {
            first.add(number, 1);
            first.end_morsel(number);
        }
        stop.start_table();
        // The second morsel of the second table is enough, if only the first one was done.
        let number = stop.start_morsel(1);
        first.add(number, 10);
        assert!(number == 3 && stop.needs(0) && !stop.needs(1) && !stop.is_stopped());
        first.end_morsel(stop.start_morsel(0));
        assert!(stop.is_stopped());
    }

    #[test]
    fn a_morsel_can_be_enough_before_it_is_done() {
        let stop = Stop::new(&Cancel::new());
        let first = FirstRows::new(10, &stop);
        first.add(1, 5);
        first.add(0, 4);
        assert!(stop.needs(1));
        first.add(0, 6);
        assert!(!stop.needs(0) && stop.is_stopped());
    }

    #[test]
    fn errors_count_if_their_row_is_needed() {
        let run = |needed: usize, before: usize, order: [usize; 2]| {
            let stop = Stop::new(&Cancel::new());
            let first = FirstRows::new(needed, &stop);
            for morsel in order {
                let (rows, error) = if morsel == 1 { (2, compiler::Error::OutOfRange.into()) } else { (100, Error::Cancelled) };
                first.add(morsel, rows);
                first.fail(morsel, error);
            }
            assert!(!stop.needs(1) && !stop.is_stopped());
            first.add(0, before);
            first.end_morsel(0);
            assert!(stop.is_stopped());
            first.error()
        };
        // Threads can find them in any order.
        for order in [[1, 3], [3, 1]] {
            assert!(run(7, 5, order).is_none());
            assert!(matches!(run(8, 5, order), Some(Error::Compiler(_))));
        }
    }
}
