//! What sorted rows have to do with groups: where each one ends, and which rows are the same.

use super::Sorted;
use compiler::{Bytes, Order};
use std::ops::Range;

/// Tells whether two rows belong to the same group.
pub struct Groups<'a> {
    pub order: &'a Order,
    /// How many of the first bits of a row belong to the group, and how many of the first keys that are text.
    pub bits: usize,
    pub texts: usize,
}

impl Groups<'_> {
    pub fn same(&self, a: &[i64], b: &[i64]) -> bool {
        let (whole, rest) = (self.bits / 64, self.bits % 64);
        let same_rest = || rest == 0 || (a[whole] ^ b[whole]) as u64 >> (64 - rest) == 0;
        a[..whole] == b[..whole] && same_rest() && self.order.texts[..self.texts].iter().all(|text| same_text(a, b, text.at))
    }

    /// Whether all of these rows are in one group. Most parts of a large table are, or have the first row of another group early on.
    pub fn all_same(&self, rows: &[i64], words: usize) -> bool {
        const AT_ONCE: usize = 256;
        let (bits, first) = (self.bits, &rows[..words]);
        if self.texts > 0 || bits > 64 {
            return rows.chunks_exact(words).all(|row| self.same(first, row));
        }
        let is_same = |rows: &[i64]| rows.iter().step_by(words).fold(0, |different, word| different | (word ^ first[0])) as u64 >> (64 - bits) == 0;
        // Without any bits, there's only one group.
        bits == 0 || rows.chunks(AT_ONCE * words).all(is_same)
    }

    /// The same as for two rows, but also for the value.
    pub fn same_value(&self, a: &[i64], b: &[i64]) -> bool {
        Groups { order: self.order, bits: self.order.key_bits, texts: self.order.texts.len() }.same(a, b)
    }
}

/// Whether two rows have the same string at this word.
fn same_text(a: &[i64], b: &[i64], at: usize) -> bool {
    let [a, b] = [a, b].map(|row| Bytes { first: row[at] as u64, rest: row[at + 1] as u64 });
    a.first == b.first && (a.rest == b.rest || a.has_address() && unsafe { a.bytes() == b.bytes() })
}

/// Sorted rows, or pairs of a word and a pointer to a row.
#[derive(Clone, Copy)]
pub struct Rows<'r> {
    numbers: &'r [i64],
    /// How many words a row has.
    words: usize,
    are_pairs: bool,
}

impl<'r> Rows<'r> {
    pub fn new(sorted: &Sorted<'r>, words: usize) -> Self {
        match *sorted {
            Sorted::Rows(numbers) => Rows { numbers, words, are_pairs: false },
            Sorted::Pairs(numbers) => Rows { numbers, words, are_pairs: true },
        }
    }

    /// Other rows of the same kind.
    pub fn replaced<'o>(&self, numbers: &'o [i64]) -> Rows<'o> {
        Rows { numbers, ..*self }
    }

    /// The size of what is moved.
    fn size(&self) -> usize {
        if self.are_pairs { 2 } else { self.words }
    }

    pub fn len(&self) -> usize {
        self.numbers.len() / self.size()
    }

    /// Only as long as the part exists, which this can't know about pointers.
    pub fn row(&self, number: usize) -> &[i64] {
        let own = &self.numbers[number * self.size()..][..self.size()];
        if self.are_pairs { unsafe { std::slice::from_raw_parts(own[1] as *const i64, self.words) } } else { own }
    }

    /// The numbers of these rows, as they are.
    pub fn some(&self, rows: Range<usize>) -> &'r [i64] {
        &self.numbers[rows.start * self.size()..rows.end * self.size()]
    }

    /// Where the group of a row ends. Looks further and further away, so large groups don't take long.
    pub fn end_of_group(&self, start: usize, groups: &Groups) -> usize {
        let first = self.row(start);
        let (mut inside, mut step) = (start, 1);
        let mut outside = loop {
            let next = inside + step;
            if next >= self.len() {
                break self.len();
            }
            if !groups.same(first, self.row(next)) {
                break next;
            }
            (inside, step) = (next, step * 2);
        };
        while inside + 1 < outside {
            let middle = inside + (outside - inside) / 2;
            if groups.same(first, self.row(middle)) { inside = middle } else { outside = middle }
        }
        outside
    }
}
