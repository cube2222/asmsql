//! For joins where each row only gets its best match, as in `ASOF JOIN`: when the left side can be stored instead of the right one.
//!
//! ```text
//! SELECT t.id, p.price FROM trades AS t ASOF JOIN prices AS p ON p.symbol = t.symbol AND t.time >= p.time
//! ```
//!
//! If there are far fewer trades, they are stored in the order of time. Each price then belongs to the first trade of its symbol that isn't earlier, which only keeps the latest one.
//! In the end, a trade without any price of its own has the same as the one before it. So only one price is stored for each trade.

use super::{Joins, Link};
use crate::{Comparison, Expr};

/// How many times as many rows the right side needs, so that the left one is stored. Each thread keeps a match for every row on the left, and these are read once more. For 10 million
/// rows on the right, that took 1.3 times the CPU time at this limit, but less than half of the memory. With 16, it was up to 1.4 times, and with 1,000 or more, a third of the memory.
pub(super) const FAR_MORE: usize = 32;

/// Both sides of the condition that says what the best match is.
pub(crate) struct Times {
    /// What the rows of the left table are sorted by, for its own columns.
    pub left: Expr,
    /// The same number of the right table is compared with that, after adding the offset.
    pub right: Expr,
    pub op: Comparison,
    pub offset: i64,
}

impl Joins {
    /// Finds out for which links that's possible.
    pub(super) fn with_best(mut self) -> Joins {
        for number in 0..self.links.len() {
            let Some(times) = self.times(&self.links[number]) else { continue };
            // A table is only sorted by a single number, which has to be right for all links that look for it by the same keys.
            let is_same = |other: &Link| {
                let is_about_same = other.finds_best && other.left == self.links[number].left && other.keys == self.links[number].keys;
                !is_about_same || self.times(other).is_some_and(|others| others.left == times.left)
            };
            self.links[number].finds_best = self.links[..number].iter().all(is_same);
        }
        self
    }

    /// `None` if something else also decides about the match, or if rows of the right side stay without one.
    pub(crate) fn times(&self, link: &Link) -> Option<Times> {
        let (Some(best), [condition], [left], false) = (&link.best, &link.rest[..], &link.left[..], link.kind.keeps_right()) else { return None };
        let (of_left, of_right) = (self.end(condition, *left)?, self.end(condition, link.right)?);
        let is_smaller = matches!(of_right.op, Comparison::Lt | Comparison::Le);
        // The numbers of texts only say which one of two is larger if one of them is stored.
        if of_right.order.ty.is_text() {
            return None;
        }
        // Only filters can compare texts for pairs of rows.
        let compares_texts = [&of_left, &of_right].iter().any(|end| end.value.inputs().iter().any(|input| input.compares_texts()));
        let has_order = is_smaller == best.is_largest && self.best_of(link.right).is_some_and(|(order, _)| order == of_right.order);
        // Rows on the left that are null there get a number after all others.
        let known = of_left.order.bounds(&|column| self.tables[*left].facts.of(column));
        let has_number_for_null = !known.nullable || known.max < i64::MAX;
        let offset = of_right.offset.checked_sub(of_left.offset)?;
        (has_order && !compares_texts && has_number_for_null).then(|| Times { offset, op: of_right.op, left: of_left.order, right: of_right.order })
    }
}
