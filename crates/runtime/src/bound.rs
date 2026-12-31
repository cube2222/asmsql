//! What the best rows so far say about all others. See [`Order`].

use compiler::Order;
pub use extension::{Bound, Start, TextBound};
use std::{
    cmp::Ordering,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};

/// For the string in the first key of one of the best rows. Others with the same one are only better if there are more keys.
pub fn of_text(text: &[u8], order: &Order) -> TextBound {
    TextBound { text: text.into(), descending: order.texts[0].descending, included: order.key_bits > 64 }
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
