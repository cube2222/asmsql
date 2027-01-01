//! What a query wants of a table. A format has to return the columns, and can ignore everything else.

use crate::{BestRows, ColumnType, Condition, KeyCondition, NullCondition, TextCondition, TextKeyCondition, Type};
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct Wanted {
    /// Each of them once. A [`ReadBatch`](crate::ReadBatch) numbers them by their places in here.
    pub columns: Vec<WantedColumn>,
    pub hints: Hints,
}

/// A column of the files.
#[derive(Clone, Debug, PartialEq)]
pub struct WantedColumn {
    /// Its number in the table.
    pub number: usize,
    /// As what its values have to come. That's its type in the file. Only decimals with more than 18 digits can also be a [`Type::LargeDecimal`], and a reader has to have both ways.
    pub ty: Type,
    /// A hint: what the query does with it.
    pub needs: Needs,
}

/// All of this can save work, but the engine looks at every row again.
///
/// A condition can also be about a column that comes from the names of files, such as `filename`. Their numbers come after those of all columns in the files, and the engine looks at them itself.
#[derive(Clone, Debug, Default)]
pub struct Hints {
    /// Rows only matter if all of these are true.
    pub conditions: Vec<Condition>,
    pub text_conditions: Vec<TextCondition>,
    pub key_conditions: Vec<KeyCondition>,
    pub text_key_conditions: Vec<TextKeyCondition>,
    pub null_conditions: Vec<NullCondition>,
    /// Only so many of the first rows of the table matter. That's certain, and it counts rows before any condition, because it's only set if the query has none. So a source can pass it on as a
    /// `LIMIT`.
    pub enough: Option<usize>,
    /// Only the best rows matter.
    pub best: Option<BestRows>,
    /// Whether the query probably doesn't need all of the table.
    pub can_end_early: bool,
}

impl Hints {
    /// Only the conditions of some columns, which have another number in another table.
    pub fn about(&self, column: &dyn Fn(usize) -> Option<usize>) -> Hints {
        Hints {
            conditions: self.conditions.iter().filter_map(|condition| Some(Condition { column: column(condition.column)?, ..*condition })).collect(),
            text_conditions: self.text_conditions.iter().filter_map(|condition| Some(TextCondition { column: column(condition.column)?, ..condition.clone() })).collect(),
            key_conditions: self.key_conditions.iter().filter_map(|condition| Some(KeyCondition { column: column(condition.column)?, ..condition.clone() })).collect(),
            text_key_conditions: self.text_key_conditions.iter().filter_map(|condition| Some(TextKeyCondition { column: column(condition.column)?, ..condition.clone() })).collect(),
            null_conditions: self.null_conditions.iter().filter_map(|condition| Some(NullCondition { column: column(condition.column)?, ..*condition })).collect(),
            ..Hints::default()
        }
    }

    /// Rows only matter if the conditions of both are true.
    pub fn add_conditions(&mut self, others: Hints) {
        self.conditions.extend(others.conditions);
        self.text_conditions.extend(others.text_conditions);
        self.key_conditions.extend(others.key_conditions);
        self.text_key_conditions.extend(others.text_key_conditions);
        self.null_conditions.extend(others.null_conditions);
    }
}

/// What a query does with a column.
#[derive(Clone, Debug, PartialEq)]
pub struct Needs {
    /// Whether a filter needs it. The others are often only needed in few rows.
    pub is_for_filters: bool,
    /// Of intervals: whether nobody needs them as a whole, but only their months, days or microseconds.
    pub only_parts: bool,
    /// How much of each list.
    pub lists: ListPart,
    /// If these are all that's needed of the lists. A reader that [answers](crate::ReadBatch::answers) them doesn't have to make any.
    pub questions: Vec<ListQuestion>,
    /// Of texts: patterns that the query compares them with. A reader that can say [which rows match](crate::ReadBatch::matching) doesn't have to make the texts for that. It can still need them for
    /// something else.
    pub patterns: Vec<TextPattern>,
}

impl Needs {
    pub const ALL: Needs = Needs { is_for_filters: false, only_parts: false, lists: ListPart::All, questions: vec![], patterns: vec![] };
}

/// A pattern of `LIKE` that only consists of texts and `%`. Everything else isn't passed on, such as `ILIKE` and `_`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextPattern {
    /// What's between each `%`. A text has to start with the first part and end with the last one, and both can be empty. The others aren't, and come between these, one after the other. There are at
    /// least two parts, because a pattern without `%` is a comparison.
    pub parts: Vec<Arc<[u8]>>,
}

impl TextPattern {
    /// A simple version, for tests and for what a reader can't answer in another way.
    pub fn matches(&self, text: &[u8]) -> bool {
        let (Some((first, rest)), Some(last)) = (self.parts.split_first(), self.parts.last()) else { return false };
        let within = &rest[..rest.len() - 1];
        let Some(mut left) = text.strip_prefix(&**first).and_then(|text| text.strip_suffix(&**last)) else { return false };
        // The first place of each part leaves the most for the next ones.
        within.iter().all(|part| {
            let found = left.windows(part.len()).position(|bytes| *bytes == **part);
            found.inspect(|at| left = &left[at + part.len()..]).is_some()
        })
    }
}

/// How much of a list some functions need. Another list where that's the same is just as good for them, and can have far fewer values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListPart {
    All,
    /// Only how many values there are.
    Count,
    /// So many values from the start, or from the end.
    First(usize),
    Last(usize),
}

impl ListPart {
    /// For functions that need either of both.
    pub fn and(self, other: ListPart) -> ListPart {
        match (self, other) {
            (a, b) if a == b => a,
            (ListPart::First(a), ListPart::First(b)) => ListPart::First(a.max(b)),
            (ListPart::Last(a), ListPart::Last(b)) => ListPart::Last(a.max(b)),
            _ => ListPart::All,
        }
    }
}

/// Something about a list. All of these are null without one. Places are counted from 1, or from the end if they're negative. There's never anything at 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListQuestion {
    /// How many values it has, also counting nulls.
    Length,
    HasNulls,
    /// Whether one of its values is this one.
    Has(ListValue),
    /// The first place where it is, or 0.
    PlaceOf(ListValue),
    /// The value at a place.
    At(i64),
    /// Whether there's one that isn't null.
    IsAt(i64),
    /// Its numbers, right after each other, as the bytes of a text. If any of them is null, that has one more byte, and can have anything in it. Only for floats.
    Numbers,
}

impl ListQuestion {
    /// Whether these are about vectors: only their numbers, and maybe how many there are.
    pub fn are_about_vectors(questions: &[ListQuestion]) -> bool {
        questions.contains(&ListQuestion::Numbers) && questions.iter().all(|question| matches!(question, ListQuestion::Numbers | ListQuestion::Length))
    }

    /// In which type the answers come, given that of the values.
    pub fn ty(&self, of: Type) -> ColumnType {
        match self {
            ListQuestion::At(_) => of.stored(),
            ListQuestion::Numbers => ColumnType::Text,
            _ => ColumnType::Int32,
        }
    }
}

/// A value of a list. Numbers have the bits that they have there, and it's never a `NaN`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListValue {
    Number(i64),
    Text(Arc<[u8]>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let matches = |pattern: &str, text: &str| TextPattern { parts: pattern.split('%').map(|part| part.as_bytes().into()).collect() }.matches(text.as_bytes());
        for (pattern, text) in [("%", ""), ("%", "abc"), ("a%", "a"), ("%c", "abc"), ("%b%", "abc"), ("a%c", "ac"), ("%a%b%", "xaxbx"), ("%aa%a%", "aaa"), ("ab%b%", "abb"), ("%ä%", "xäx")] {
            assert!(matches(pattern, text), "{pattern} and {text}");
        }
        for (pattern, text) in [("a%", ""), ("a%", "ba"), ("%c", "cb"), ("%b%", "ac"), ("aba%aba", "aba"), ("%a%b%", "ba"), ("%aa%aa%", "aaa"), ("ab%b%", "ab"), ("%b%b", "ab")] {
            assert!(!matches(pattern, text), "{pattern} and {text}");
        }
    }
}
