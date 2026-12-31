//! What the best rows so far say about all others, going by the start of rows that are sorted. See [`Order`].

use compiler::Order;
use std::{
    cmp::{Ordering, Reverse},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};

/// The first word of a row and, if that has the first bytes of a string, the string.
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

/// Rows are only good enough if their start isn't after this.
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
    /// For the string in the first key of one of the best rows. Others with the same one are only better if there are more
    /// keys.
    pub fn new(text: &[u8], order: &Order) -> Self {
        TextBound { text: text.into(), descending: order.texts[0].descending, included: order.key_bits > 64 }
    }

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

/// The strictest bound that a thread has found.
pub struct SharedBound {
    /// Whether no row can be good enough anymore.
    is_over: AtomicBool,
    /// Looking at this is often enough.
    word: AtomicU64,
    /// The first word can be larger than that, if a stricter one came without a string.
    whole: Mutex<Bound>,
}

impl SharedBound {
    pub fn new() -> Self {
        SharedBound { is_over: AtomicBool::new(false), word: AtomicU64::new(u64::MAX), whole: Mutex::new(Bound::NONE) }
    }

    pub fn end(&self) {
        self.is_over.store(true, Relaxed);
    }

    pub fn word(&self) -> u64 {
        self.word.load(Relaxed)
    }

    pub fn tighten(&self, bound: Bound) {
        self.word.fetch_min(bound.word, Relaxed);
        if bound.text.is_some() {
            let mut whole = self.whole.lock().unwrap();
            if bound.is_stricter(&whole) {
                *whole = bound;
            }
        }
    }

    pub fn admits(&self, least: &Start) -> bool {
        match least.word.cmp(&self.word()) {
            _ if self.is_over.load(Relaxed) => false,
            Ordering::Less => true,
            Ordering::Equal => least.text.is_none() || self.whole.lock().unwrap().admits(least),
            Ordering::Greater => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_decide_if_the_words_are_the_same() {
        let start = |word, text: Option<&str>| Start { word, text: text.map(|text| text.as_bytes().into()) };
        let bound = |word, text: &str, descending, included| Bound { word, text: Some(TextBound { text: text.as_bytes().into(), descending, included }) };
        let shared = SharedBound::new();
        assert!(shared.admits(&start(u64::MAX, Some("z"))));
        shared.tighten(bound(5, "m", false, true));
        shared.tighten(bound(5, "n", false, false));
        shared.tighten(bound(6, "a", false, false));
        for (word, text, admitted) in [(4, Some("z"), true), (6, Some("a"), false), (5, Some("m"), true), (5, Some("ma"), false), (5, None, true)] {
            assert_eq!(shared.admits(&start(word, text)), admitted, "{word} {text:?}");
        }
        shared.tighten(bound(5, "m", false, false));
        assert!(!shared.admits(&start(5, Some("m"))) && shared.admits(&start(5, Some("lz"))));
        // Nothing is known about the string of this one.
        shared.tighten(Bound { word: 3, text: None });
        assert!(shared.admits(&start(3, Some("z"))) && !shared.admits(&start(4, Some("a"))));
        shared.end();
        assert!(!shared.admits(&start(0, None)));

        let descending = bound(1, "m", true, false);
        assert!(descending.admits(&start(1, Some("n"))) && !descending.admits(&start(1, Some("m"))) && !descending.admits(&start(1, Some("a"))));
        assert!(bound(1, "n", true, false).is_stricter(&descending) && !bound(1, "a", true, false).is_stricter(&descending));
    }
}
