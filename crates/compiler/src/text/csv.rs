//! Fields of a CSV file, with quotes if they need them:
//!
//! ```text
//! a b → a b    a,b → "a,b"    say "a" → "say ""a"""    (nothing) → ""
//! ```
//!
//! An empty text gets them because nothing between two delimiters stands for null.

use super::{TextVars, length, quote};
use backend::{Builder, P, Val, Var, X};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CsvField {
    pub delimiter: u8,
    pub quote: u8,
    /// What stands for null. A text that's the same gets quotes.
    pub null: Vec<u8>,
}

impl CsvField {
    /// A text with one of them needs quotes.
    fn special(&self) -> [u8; 4] {
        [self.delimiter, self.quote, b'\n', b'\r']
    }

    /// The length of what stands for null, and its first 4 bytes. If they are the same for a longer text, it gets quotes that it doesn't need, but that's rare.
    fn start_of_null(&self) -> u64 {
        super::Bytes::new(&self.null).first
    }

    /// A simple version.
    pub fn apply(&self, text: &[u8]) -> Vec<u8> {
        let needs_quotes = text.is_empty() || super::Bytes::new(text).first == self.start_of_null() || text.iter().any(|byte| self.special().contains(byte));
        if !needs_quotes {
            return text.to_vec();
        }
        let inside = text.iter().flat_map(|byte| (*byte == self.quote).then_some(self.quote).into_iter().chain([*byte]));
        [self.quote].into_iter().chain(inside).chain([self.quote]).collect()
    }

    /// Emits it for a single text, which stays where it is if it doesn't need quotes. This starts new blocks. New ones go to `strings`, which moves on.
    pub fn emit(&self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        let result = [text.first, text.rest].map(|number| {
            let number = f.get(number);
            f.variable(number)
        });
        let (quoted, done) = (f.label(), f.label());
        let (start, len) = (text.start(f), length(f, text.first));
        let (start, len) = (f.variable(start), f.variable(len));
        f.branch_zero(len, quoted);
        if !self.null.is_empty() {
            let null = f.constant::<X>(self.start_of_null());
            let other = f.eor_x(text.first, null);
            f.branch_zero(other, quoted);
        }
        quote::branch_if_any(f, start, len, &self.special(), quoted);
        f.jump(done);

        f.place(quoted);
        let numbers = quote::put_in_quotes(f, start, len, strings, self.quote, (self.quote, &[self.quote]));
        result.iter().zip(numbers).for_each(|(result, number)| f.set(*result, number));
        f.place(done);
        result.map(|number| f.get(number))
    }
}
