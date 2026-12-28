//! Picks one of several constants by a number, such as the name of a month. That's faster than comparing the number with each one, unless there are only a few.

use super::{
    lanes::{Calculator, Lanes},
    number_set::{distances, lanes},
    rows::Scalar,
};
use crate::{Bounds, ConstantText};
use backend::{Builder, Cond, D2, P, S4, Val, X};
use std::{fmt, ops::Range};

#[derive(PartialEq)]
pub struct NumberTable {
    /// What's looked up is the distance from this number.
    first: i64,
    /// For each distance, and at the end the one for all numbers that are further away.
    results: Vec<i64>,
    /// Whether that one is also for null. Otherwise, null stays null.
    has_others: bool,
    /// Some of the results can be addresses of these.
    texts: Vec<ConstantText>,
}

/// As a number of results. Larger ones could take longer to load than what they save.
const LARGEST: i128 = 1000;

impl NumberTable {
    /// Given the results for some numbers, where the first one counts if a number comes more than once, and the one for all others. If there's none, only null has no
    /// result. `None` if the numbers are too far apart.
    pub fn new(known: &[(i64, i64)], others: Option<i64>, texts: Vec<ConstantText>) -> Option<NumberTable> {
        let (first, last) = (known.iter().map(|(number, _)| *number).min()?, known.iter().map(|(number, _)| *number).max()?);
        if last as i128 - first as i128 >= LARGEST {
            return None;
        }
        let mut results = vec![others.unwrap_or(0); (last - first) as usize + 2];
        for (number, result) in known.iter().rev() {
            results[(number - first) as usize] = *result;
        }
        Some(NumberTable { first, results, has_others: others.is_some(), texts })
    }

    pub fn result(&self, number: Option<i64>) -> Option<i64> {
        let others = self.results.len() - 1;
        match number {
            None if !self.has_others => None,
            None => Some(self.results[others]),
            Some(number) => Some(self.results[usize::try_from(number as i128 - self.first as i128).map_or(others, |distance| distance.min(others))]),
        }
    }

    /// Without null.
    pub fn bounds(&self) -> Bounds {
        let results = || self.results.iter().copied();
        Bounds::new(results().min().expect("there are some"), results().max().expect("there are some"))
    }

    pub fn has_others(&self) -> bool {
        self.has_others
    }

    pub fn texts(&self) -> &[ConstantText] {
        &self.texts
    }

    /// The memory that its code reads.
    pub fn memory(&self) -> Range<usize> {
        let range = self.results.as_ptr_range();
        range.start as usize..range.end as usize
    }

    /// Emits the lookup of four numbers. Those where `valid` isn't set are null.
    pub fn lanes(&self, c: &mut Calculator, value: Lanes, valid: Option<Val<S4>>, bounds: Bounds) -> [Val<D2>; 2] {
        let mut distances = distances(c, self.first, value, bounds);
        let f = &mut *c.f;
        if let Some(valid) = valid.filter(|_| self.has_others) {
            // That's further away than all others.
            let all = f.constant::<S4>([u32::MAX; 4]);
            distances = f.select(valid, distances, all);
        }
        // Whatever a file says about its bounds, it must not decide which memory we read.
        let last = f.constant::<S4>([self.results.len() as u32 - 1; 4]);
        let places = f.umin_4s(distances, last);
        let [a, b, c, d] = lanes(f, places);
        let start = f.constant::<P>(self.results.as_ptr() as u64);
        [[a, b], [c, d]].map(|[low, high]| {
            let (low, high) = (f.ldr_d_at(start, low), f.ldr_x_at(start, high));
            f.ins_high(low.cast(), high)
        })
    }

    /// The same for a single number.
    pub fn scalar(&self, f: &mut Builder, value: Scalar) -> Scalar {
        let (first, last) = (f.constant::<X>(self.first as u64), f.constant::<X>(self.results.len() as u64 - 1));
        let mut distance = if self.first == 0 { value.number } else { f.sub_x(value.number, first) };
        let mut present = value.present;
        if let Some(present) = present.take_if(|_| self.has_others) {
            let zero = f.constant::<X>(0);
            distance = f.select_x(present, Cond::Ne, zero, distance, last);
        }
        let place = f.select_x(distance, Cond::BelowEq, last, distance, last);
        let start = f.constant::<P>(self.results.as_ptr() as u64);
        Scalar { number: f.ldr_x_at(start, place), present }
    }
}

impl fmt::Debug for NumberTable {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (others, results) = self.results.split_last().expect("there are some");
        write!(f, "{results:?} from {}", self.first)?;
        if self.has_others { write!(f, ", otherwise {others}") } else { Ok(()) }
    }
}
