//! Which rows can be among the best ones, as in `ORDER BY t DESC LIMIT 10`.
//!
//! A format that knows the smallest and largest value of some rows can leave them out once better ones were found. It doesn't have to know how the engine sorts, only that a [`Start`] is
//! where a row comes in its order.

use crate::{Statistics, Type};
use std::{
    cmp::{Ordering, Reverse},
    fmt::Debug,
    sync::Arc,
};

/// A hint: only the best rows are needed, going by any of these keys.
#[derive(Clone, Debug)]
pub struct BestRows {
    pub keys: Vec<BestKey>,
    /// How many of them, by each key.
    pub needed: usize,
    /// Whether the best ones of some rows are certainly good enough. If not, a filter could leave them out.
    pub is_certain: bool,
}

/// What rows are sorted by.
#[derive(Clone, Debug)]
pub struct BestKey {
    /// The number of a column in the table.
    pub column: usize,
    /// Only for texts.
    pub descending: bool,
    pub order: Arc<dyn KeyOrder>,
}

pub trait KeyOrder: Debug + Send + Sync {
    /// The first and the last start that some rows can have, given how many they are, and what's known about the values of the column.
    fn ends(&self, known: &Statistics, rows: usize, ty: Type) -> [Start; 2];
}

/// Where a row comes in the order of a query: the first bits of what the engine sorts by and, if these are the first bytes of a string, the string.
#[derive(Clone, Debug, Default)]
pub struct Start {
    pub word: u64,
    /// `None` if it's null, not text, or not known.
    pub text: Option<Arc<[u8]>>,
}

impl From<(u64, Option<&[u8]>)> for Start {
    fn from((word, text): (u64, Option<&[u8]>)) -> Self {
        Start { word, text: text.map(Into::into) }
    }
}

impl Start {
    /// Its string as something that's sorted in the order of the rows. If it isn't known, it could be the smallest one.
    pub fn text_in_order(&self, descending: bool) -> Option<(Option<Arc<[u8]>>, Option<Reverse<Arc<[u8]>>>)> {
        self.text.clone().map(|text| if descending { (None, Some(Reverse(text))) } else { (Some(text), None) })
    }
}

/// Rows are only among the best ones if their start isn't after this.
#[derive(Clone, Debug)]
pub struct Bound {
    pub word: u64,
    /// What decides if the word is the same. `None` means that all of these rows are good enough.
    pub text: Option<TextBound>,
}

#[derive(Clone, Debug)]
pub struct TextBound {
    pub text: Arc<[u8]>,
    pub descending: bool,
    /// Whether rows with the same string are good enough.
    pub included: bool,
}

impl TextBound {
    /// How another string compares with this one in the order of the rows.
    fn compare(&self, text: &[u8]) -> Ordering {
        let order = text.cmp(&self.text);
        if self.descending { order.reverse() } else { order }
    }
}

impl Bound {
    /// All rows are good enough.
    pub const NONE: Bound = Bound { word: u64::MAX, text: None };

    /// A bound for the best rows, if so many are needed. Takes the largest start that some rows can have, and how many they are.
    pub fn of_enough(mut largest: Vec<(Start, usize)>, needed: usize, descending: bool) -> Bound {
        // Without a string, the largest one could be anything.
        largest.sort_by_cached_key(|(most, _)| (most.word, most.text.is_none(), most.text_in_order(descending)));
        let mut rows = 0;
        let enough = largest.into_iter().find(|(_, more)| {
            rows += more;
            rows >= needed
        });
        enough.map_or(Bound::NONE, |(Start { word, text }, _)| Bound { word, text: text.map(|text| TextBound { text, descending, included: true }) })
    }

    /// Whether some rows may be good enough, given the smallest start that they can have.
    pub fn admits(&self, least: &Start) -> bool {
        least.word < self.word || least.word == self.word && self.admits_text(least.text.as_deref())
    }

    fn admits_text(&self, least: Option<&[u8]>) -> bool {
        let (Some(bound), Some(least)) = (&self.text, least) else { return true };
        bound.compare(least).is_lt() || bound.included && *least == *bound.text
    }

    /// Whether it rules out more rows than another one.
    pub fn is_stricter(&self, other: &Bound) -> bool {
        match (&self.text, &other.text) {
            _ if self.word != other.word => self.word < other.word,
            (Some(text), Some(other)) => other.compare(&text.text).then(text.included.cmp(&other.included)).is_lt(),
            (text, other) => text.is_some() && other.is_none(),
        }
    }
}
