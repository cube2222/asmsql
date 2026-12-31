//! Which rows can match the conditions of a query, going by what's known about many of them at once.
//!
//! These are only hints: the engine looks at each row again that comes out. So a row that can't match may still come, but no row that matches may be missing, unless the file says something wrong.

use extension::{Comparison, Condition, Hints, KeyCondition, Statistics, TextCondition, TextKeyCondition, TextRange};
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

    /// Whether a text can match all conditions about its column.
    pub fn can_match_text(&self, column: usize, text: &[u8]) -> bool {
        self.can_match(column, 1, &Statistics { texts: [Some(text); 2], nulls: Some(0), ..Statistics::default() })
    }

    /// How long a text has to be for that. `None` if it can have any length.
    pub fn lengths(&self, column: usize) -> Option<Lengths> {
        let only = |range: &'_ TextRange| match (&range.from, &range.to) {
            (Some(from), Some(to)) if from.text == to.text => Some(from.text.len()),
            _ => None,
        };
        let texts = self.texts.iter().filter(|condition| condition.column == column && !condition.negated).filter_map(|condition| Some(Lengths::new([only(&condition.range)?].into_iter())));
        let keys = self.text_keys.iter().filter(|condition| condition.column == column).map(|condition| Lengths::new(condition.texts.iter().map(|text| text.len())));
        texts.chain(keys).reduce(Lengths::and)
    }
}

/// Some lengths of texts. Compressed ones say how long they are, so most of them can be ruled out before they're decoded.
#[derive(Debug)]
pub struct Lengths {
    /// For each length whether it's one of them. The last one isn't, and stands for all that are longer.
    are_wanted: Vec<bool>,
}

impl Lengths {
    fn new(lengths: impl Iterator<Item = usize>) -> Self {
        let mut are_wanted = vec![false];
        for len in lengths {
            are_wanted.resize(are_wanted.len().max(len + 2), false);
            are_wanted[len] = true;
        }
        Lengths { are_wanted }
    }

    /// Only those in both.
    fn and(mut self, other: Self) -> Self {
        self.are_wanted.truncate(other.are_wanted.len());
        self.are_wanted.iter_mut().zip(other.are_wanted).for_each(|(is_wanted, other)| *is_wanted &= other);
        *self.are_wanted.last_mut().expect("there's always one") = false;
        self
    }

    /// Which of these are among them.
    pub fn find(&self, lengths: &[i32]) -> Vec<u32> {
        let last = self.are_wanted.len() - 1;
        let (mut found, mut count) = (vec![0; lengths.len()], 0);
        // Without a branch, because which ones have the right length is random.
        for (i, len) in lengths.iter().enumerate() {
            found[count] = i as u32;
            count += self.are_wanted[(*len as u32 as usize).min(last)] as usize;
        }
        found.truncate(count);
        found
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

    #[test]
    fn lengths_of_texts() {
        let only = |text: &str, negated: bool| TextCondition { column: 1, range: TextRange::only(text.as_bytes()), negated };
        let one_of = |texts: &[&str]| TextKeyCondition { column: 1, texts: texts.iter().map(|text| text.as_bytes().into()).collect() };
        let lengths = |texts: &[TextCondition], text_keys: &[TextKeyCondition]| {
            let lengths = Conditions { texts, text_keys, ..Conditions::default() }.lengths(1)?;
            Some(lengths.find(&[0, 1, 2, 3, 4, 5, 6, 7, 1 << 30, -1]))
        };
        assert_eq!(lengths(&[only("abc", false)], &[]), Some(vec![3]));
        assert_eq!(lengths(&[only("", false)], &[]), Some(vec![0]));
        assert_eq!(lengths(&[], &[one_of(&["a", "abcd", "abcde"])]), Some(vec![1, 4, 5]));
        // All of them have to be true.
        assert_eq!(lengths(&[only("abcd", false)], &[one_of(&["a", "abcd", "abcde"])]), Some(vec![4]));
        assert_eq!(lengths(&[only("a", false), only("ab", false)], &[]), Some(vec![]));
        // These can have any length.
        assert_eq!(lengths(&[only("abc", true), TextCondition { column: 1, range: TextRange::starting_with(b"abc"), negated: false }], &[]), None);
        assert_eq!(lengths(&[TextCondition { column: 0, ..only("abc", false) }], &[]), None);
    }
}
