//! Conditions about a single column, which can say that nobody needs a part of a table.

use std::{fmt, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Comparison {
    #[inline]
    pub fn holds(self, left: i64, right: i64) -> bool {
        match self {
            Comparison::Eq => left == right,
            Comparison::Ne => left != right,
            Comparison::Lt => left < right,
            Comparison::Le => left <= right,
            Comparison::Gt => left > right,
            Comparison::Ge => left >= right,
        }
    }

    /// The one that is true whenever this isn't.
    pub fn negated(self) -> Self {
        match self {
            Comparison::Eq => Comparison::Ne,
            Comparison::Ne => Comparison::Eq,
            Comparison::Lt => Comparison::Ge,
            Comparison::Le => Comparison::Gt,
            Comparison::Gt => Comparison::Le,
            Comparison::Ge => Comparison::Lt,
        }
    }

    /// The same comparison with its sides swapped.
    pub fn swapped(self) -> Self {
        match self {
            Comparison::Lt => Comparison::Gt,
            Comparison::Le => Comparison::Ge,
            Comparison::Gt => Comparison::Lt,
            Comparison::Ge => Comparison::Le,
            same => same,
        }
    }
}

/// A comparison between a column and a constant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Condition {
    /// By its number in the scanned table.
    pub column: usize,
    pub op: Comparison,
    pub constant: i64,
}

impl Condition {
    /// Whether it's true for all values from `min` to `max`.
    #[inline]
    pub fn always_holds(&self, min: i64, max: i64) -> bool {
        match self.op {
            Comparison::Eq => min == self.constant && max == self.constant,
            Comparison::Ne => !(min..=max).contains(&self.constant),
            Comparison::Lt | Comparison::Le => self.op.holds(max, self.constant),
            Comparison::Gt | Comparison::Ge => self.op.holds(min, self.constant),
        }
    }

    /// Whether it can be true for any value from `min` to `max`.
    #[inline]
    pub fn can_hold(&self, min: i64, max: i64) -> bool {
        match self.op {
            Comparison::Eq => (min..=max).contains(&self.constant),
            Comparison::Ne => min != self.constant || max != self.constant,
            Comparison::Lt | Comparison::Le => self.op.holds(min, self.constant),
            Comparison::Gt | Comparison::Ge => self.op.holds(max, self.constant),
        }
    }
}

/// Whether there has to be no value in a column, or any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NullCondition {
    pub column: usize,
    pub is_null: bool,
}

/// Whether the value of a column is one of these numbers, which are sorted. They are the keys of a table that was stored.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyCondition {
    pub column: usize,
    pub numbers: Arc<[i64]>,
}

impl KeyCondition {
    /// Whether it can be true for any value from `min` to `max`.
    #[inline]
    pub fn can_hold(&self, min: i64, max: i64) -> bool {
        self.numbers.get(self.numbers.partition_point(|number| *number < min)).is_some_and(|next| *next <= max)
    }
}

/// The same for texts.
#[derive(Clone, Debug, PartialEq)]
pub struct TextKeyCondition {
    pub column: usize,
    pub texts: Arc<[Arc<[u8]>]>,
}

impl TextKeyCondition {
    /// Whether it can be true for any value from `min` to `max`, if these are known.
    #[inline]
    pub fn can_hold(&self, min: Option<&[u8]>, max: Option<&[u8]>) -> bool {
        let first = min.map_or(0, |min| self.texts.partition_point(|text| **text < *min));
        self.texts.get(first).is_some_and(|next| max.is_none_or(|max| **next <= *max))
    }
}

/// The same for a column with text: whether its value is in a range, or that it isn't.
#[derive(Clone, Debug, PartialEq)]
pub struct TextCondition {
    pub column: usize,
    pub range: TextRange,
    pub negated: bool,
}

impl TextCondition {
    /// Whether it can be true for any value from `min` to `max`, if these are known.
    #[inline]
    pub fn can_hold(&self, min: Option<&[u8]>, max: Option<&[u8]>) -> bool {
        if self.negated {
            return ![min, max].iter().all(|end| end.is_some_and(|end| self.range.contains(end)));
        }
        self.range.overlaps(min, max)
    }
}

/// Strings from one to another, in the order of their bytes.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct TextRange {
    pub from: Option<TextEnd>,
    pub to: Option<TextEnd>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct TextEnd {
    pub text: Arc<[u8]>,
    /// Whether it's part of the range.
    pub included: bool,
}

impl TextEnd {
    pub fn new(text: &[u8], included: bool) -> TextEnd {
        TextEnd { text: text.into(), included }
    }
}

impl TextRange {
    pub fn only(text: &[u8]) -> TextRange {
        let end = Some(TextEnd::new(text, true));
        TextRange { from: end.clone(), to: end }
    }

    /// All strings that start with this.
    pub fn starting_with(prefix: &[u8]) -> TextRange {
        TextRange { from: Some(TextEnd::new(prefix, true)), to: after_all(prefix).map(|text| TextEnd::new(&text, false)) }
    }

    pub fn contains(&self, text: &[u8]) -> bool {
        self.is_after_start(text) && self.is_before_end(text)
    }

    fn is_after_start(&self, text: &[u8]) -> bool {
        self.from.as_ref().is_none_or(|from| *text > *from.text || from.included && *text == *from.text)
    }

    fn is_before_end(&self, text: &[u8]) -> bool {
        self.to.as_ref().is_none_or(|to| *text < *to.text || to.included && *text == *to.text)
    }

    /// Whether there can be a string in both ranges. The other one includes its ends.
    pub fn overlaps(&self, min: Option<&[u8]>, max: Option<&[u8]>) -> bool {
        min.is_none_or(|min| self.is_before_end(min)) && max.is_none_or(|max| self.is_after_start(max))
    }

    /// Only what's in both.
    pub fn and(self, other: TextRange) -> TextRange {
        // At the same place, the end that isn't included is stricter.
        let later = |a: TextEnd, b: TextEnd| if (&a.text, !a.included) >= (&b.text, !b.included) { a } else { b };
        let earlier = |a: TextEnd, b: TextEnd| if (&a.text, a.included) <= (&b.text, b.included) { a } else { b };
        TextRange { from: either(self.from, other.from, later), to: either(self.to, other.to, earlier) }
    }

    /// The smallest range with both of them.
    pub fn or(self, other: TextRange) -> TextRange {
        let earlier = |a: TextEnd, b: TextEnd| if (&a.text, !a.included) <= (&b.text, !b.included) { a } else { b };
        let later = |a: TextEnd, b: TextEnd| if (&a.text, a.included) >= (&b.text, b.included) { a } else { b };
        TextRange {
            from: self.from.zip(other.from).map(|(a, b)| earlier(a, b)),
            to: self.to.zip(other.to).map(|(a, b)| later(a, b)),
        }
    }
}

fn either(a: Option<TextEnd>, b: Option<TextEnd>, both: impl Fn(TextEnd, TextEnd) -> TextEnd) -> Option<TextEnd> {
    match (a, b) {
        (Some(a), Some(b)) => Some(both(a, b)),
        (a, b) => a.or(b),
    }
}

/// The first string that comes after all of those with this prefix, if there is one.
fn after_all(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|byte| *byte < 0xff)?;
    let mut after = prefix[..=last].to_vec();
    after[last] += 1;
    Some(after)
}

impl fmt::Debug for TextRange {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let end = |end: &Option<TextEnd>| end.as_ref().map_or(String::new(), |end| format!("{:?}", String::from_utf8_lossy(&end.text)));
        let is_open = |end: &Option<TextEnd>| end.as_ref().is_some_and(|end| !end.included);
        write!(f, "{}{}..{}{}", if is_open(&self.from) { "after " } else { "" }, end(&self.from), if is_open(&self.to) { "" } else { "=" }, end(&self.to))
    }
}
