//! Which rows can match the conditions of a query, going by what's known about many of them at once.
//!
//! These are only hints: the engine looks at each row again that comes out. So a row that can't match may still come, but no row that matches may be missing, unless the file says something wrong.

use extension::{Comparison, Condition, Hints, KeyCondition, Statistics, TextCondition, TextKeyCondition};
use std::ops::Range;

/// All of these have to be true. The numbers of their columns are those of the file.
#[derive(Clone, Copy, Debug, Default)]
pub struct Conditions<'q> {
    pub numbers: &'q [Condition],
    pub texts: &'q [TextCondition],
    pub keys: &'q [KeyCondition],
    pub text_keys: &'q [TextKeyCondition],
}

impl<'q> From<&'q Hints> for Conditions<'q> {
    fn from(hints: &'q Hints) -> Self {
        Conditions { numbers: &hints.conditions, texts: &hints.text_conditions, keys: &hints.key_conditions, text_keys: &hints.text_key_conditions }
    }
}

impl Conditions<'_> {
    /// The columns that have one.
    pub fn columns(&self) -> Vec<usize> {
        let numbers = self.numbers.iter().map(|condition| condition.column).chain(self.keys.iter().map(|condition| condition.column));
        let texts = self.texts.iter().map(|condition| condition.column).chain(self.text_keys.iter().map(|condition| condition.column));
        let mut columns: Vec<usize> = numbers.chain(texts).collect();
        columns.sort_unstable();
        columns.dedup();
        columns
    }

    /// Whether any of so many rows can match, going by a single column.
    pub fn can_match(&self, column: usize, rows: usize, known: &Statistics) -> bool {
        self.numbers.iter().filter(|condition| condition.column == column).all(|condition| known.can_hold(rows, condition))
            && self.keys.iter().filter(|condition| condition.column == column).all(|condition| known.can_hold_key(rows, condition))
            && self.texts.iter().filter(|condition| condition.column == column).all(|condition| known.can_hold_text(rows, condition))
            && self.text_keys.iter().filter(|condition| condition.column == column).all(|condition| known.can_hold_text_key(rows, condition))
    }
}

impl Conditions<'_> {
    /// Whether any of these numbers matches all conditions about a column.
    pub fn any_matches(&self, column: usize, mut numbers: impl Iterator<Item = i64>) -> bool {
        // There can be tens of thousands, so each condition has a loop over a few of them at a time.
        let mut some = Vec::with_capacity(AT_ONCE);
        loop {
            some.clear();
            some.extend(numbers.by_ref().take(AT_ONCE));
            if some.is_empty() {
                return false;
            }
            let mut matches = [true; AT_ONCE];
            for Condition { op, constant, .. } in self.numbers.iter().filter(|condition| condition.column == column) {
                let constant = *constant;
                match op {
                    Comparison::Eq => keep(&mut matches, &some, |number| number == constant),
                    Comparison::Ne => keep(&mut matches, &some, |number| number != constant),
                    Comparison::Lt => keep(&mut matches, &some, |number| number < constant),
                    Comparison::Le => keep(&mut matches, &some, |number| number <= constant),
                    Comparison::Gt => keep(&mut matches, &some, |number| number > constant),
                    Comparison::Ge => keep(&mut matches, &some, |number| number >= constant),
                }
            }
            for condition in self.keys.iter().filter(|condition| condition.column == column) {
                keep(&mut matches, &some, |number| condition.can_hold(number, number));
            }
            if matches[..some.len()].contains(&true) {
                return true;
            }
        }
    }
}

const AT_ONCE: usize = 1024;

fn keep(matches: &mut [bool], numbers: &[i64], holds: impl Fn(i64) -> bool) {
    matches.iter_mut().zip(numbers).for_each(|(matches, number)| *matches &= holds(*number));
}

/// The rows of some zones, if they are needed, from this one on. All zones have as many rows, apart from the last one, and the file has so many.
pub fn rows_of(zones: impl Iterator<Item = bool>, first: usize, rows_of_zone: usize, rows: usize) -> Vec<Range<usize>> {
    let mut all: Vec<Range<usize>> = vec![];
    for (zone, _) in zones.enumerate().map(|(i, is_needed)| (first + i, is_needed)).filter(|(_, is_needed)| *is_needed) {
        let (start, end) = (zone * rows_of_zone, ((zone + 1) * rows_of_zone).min(rows));
        match all.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => all.push(start..end),
        }
    }
    all
}

/// The rows that are in both. Each of them has its ranges in order, and none of them touch.
pub fn in_both(first: &[Range<usize>], second: &[Range<usize>]) -> Vec<Range<usize>> {
    let (mut both, mut i, mut j) = (vec![], 0, 0);
    while let (Some(a), Some(b)) = (first.get(i), second.get(j)) {
        let common = a.start.max(b.start)..a.end.min(b.end);
        if !common.is_empty() {
            both.push(common);
        }
        if a.end < b.end { i += 1 } else { j += 1 }
    }
    both
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_of_rows() {
        let zones = |bits: &[u8], rows: usize| rows_of(bits.iter().map(|bit| *bit == 1), 0, 10, rows);
        assert_eq!(zones(&[1, 1, 0, 1], 35), [0..20, 30..35]);
        assert_eq!(zones(&[0, 0], 20), []);
        assert_eq!(rows_of([true, false, true].into_iter(), 2, 10, 45), [20..30, 40..45]);
        assert_eq!(in_both(&[0..20, 30..35], &[5..32]), [5..20, 30..32]);
        assert_eq!(in_both(&[0..10, 20..30], &[10..20]), []);
        assert_eq!(in_both(&[0..40], &[0..5, 10..15, 39..40]), [0..5, 10..15, 39..40]);
    }
}
