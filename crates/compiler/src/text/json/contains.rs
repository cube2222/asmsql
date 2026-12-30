//! `json_contains(x, '"a"')`: whether a value is anywhere in another one. For an array, that's one that has all of the same values, in any order, and for an object, one that
//! has the same keys, as in DuckDB.
//!
//! Strings, words and whole numbers are only written in one way, apart from escapes. So the kernel looks for these bytes first, and most texts don't have them. The others go to
//! the simple version, which looks at each value.

use super::{Shape, parse::{any_value, parts, unescaped}, string::simple};
use crate::text::{Pattern, TextVars, search};
use backend::{Builder, Function, P, X};
use std::fmt;

/// What to look for.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Contains {
    value: Wanted,
    /// If a text has none of these, the value isn't there. Empty if that doesn't say anything.
    signs: Vec<Pattern>,
    /// Whether it's only about the whole text, as for `@>` in PostgreSQL, and not about what's further inside.
    is_at_top: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Wanted {
    /// `true`, `false` or `null`.
    Word(Vec<u8>),
    /// Without quotes and escapes.
    Text(Vec<u8>),
    Whole(i128),
    /// The bits of it. As in DuckDB, `1.0` isn't the same as `1`, but as `1e0`.
    Float(u64),
    Array(Vec<Wanted>),
    Object(Vec<(Vec<u8>, Wanted)>),
}

impl Wanted {
    fn new(value: &[u8]) -> Wanted {
        match value[0] {
            b't' | b'f' | b'n' => Wanted::Word(value.into()),
            b'"' => Wanted::Text(unescaped(&value[1..value.len() - 1])),
            b'[' => Wanted::Array(parts(value, Shape::Array).into_iter().map(|(_, value)| Wanted::new(value)).collect()),
            b'{' => Wanted::Object(parts(value, Shape::Object).into_iter().map(|(key, value)| (unescaped(key.expect("it's in an object")), Wanted::new(value))).collect()),
            _ => {
                let text = str::from_utf8(value).expect("it's a number");
                match text.parse() {
                    Ok(whole) if u64::try_from(whole).is_ok() || i64::try_from(whole).is_ok() => Wanted::Whole(whole),
                    _ => Wanted::Float(text.parse::<f64>().expect("it's a number").to_bits()),
                }
            }
        }
    }

    /// Whether a value has at least this. With `any_form`, `1.0` is the same as `1`.
    fn is_in(&self, value: &[u8], any_form: bool) -> bool {
        match (self, value[0]) {
            (Wanted::Word(word), _) => value == word,
            (Wanted::Text(text), b'"') => unescaped(&value[1..value.len() - 1]) == *text,
            (Wanted::Whole(_) | Wanted::Float(_), b'-' | b'0'..=b'9') => self.is_same_number(&Wanted::new(value), any_form),
            (Wanted::Array(wanted), b'[') => {
                let parts = parts(value, Shape::Array);
                wanted.iter().all(|wanted| parts.iter().any(|(_, value)| wanted.is_in(value, any_form)))
            }
            (Wanted::Object(wanted), b'{') => {
                let parts = parts(value, Shape::Object);
                let get = |wanted: &[u8]| parts.iter().find(|(key, _)| key.is_some_and(|key| unescaped(key) == wanted)).map(|(_, value)| *value);
                wanted.iter().all(|(key, wanted)| get(key).is_some_and(|value| wanted.is_in(value, any_form)))
            }
            _ => false,
        }
    }

    fn is_same_number(&self, other: &Wanted, any_form: bool) -> bool {
        let float = |number: &Wanted| match number {
            Wanted::Whole(whole) => *whole as f64,
            Wanted::Float(bits) => f64::from_bits(*bits),
            _ => unreachable!("they are numbers"),
        };
        let are_whole = matches!((self, other), (Wanted::Whole(_), Wanted::Whole(_)));
        self == other || any_form && !are_whole && float(self) == float(other)
    }

    /// The longest string in it, including keys, or a word or a number if it's only that. `has_numbers` says whether whole ones can only be written in one way.
    fn sign(&self, has_numbers: bool) -> Option<Vec<u8>> {
        match self {
            Wanted::Word(word) => Some(word.clone()),
            Wanted::Text(text) => Some(simple(text)),
            Wanted::Whole(number) if *number != 0 && has_numbers => Some(number.to_string().into_bytes()),
            Wanted::Whole(_) | Wanted::Float(_) => None,
            Wanted::Array(values) => values.iter().filter_map(|value| value.sign(has_numbers)).max_by_key(Vec::len),
            Wanted::Object(values) => values.iter().flat_map(|(key, value)| [Some(simple(key)), value.sign(has_numbers)]).flatten().max_by_key(Vec::len),
        }
    }

    /// Whether a value could be this one, given its first byte.
    fn can_start_with(&self, byte: u8) -> bool {
        match self {
            Wanted::Word(word) => byte == word[0],
            Wanted::Text(_) => byte == b'"',
            Wanted::Whole(_) | Wanted::Float(_) => matches!(byte, b'-' | b'0'..=b'9'),
            Wanted::Array(_) => byte == b'[',
            Wanted::Object(_) => byte == b'{',
        }
    }
}

impl Contains {
    /// `value` is valid JSON.
    pub fn new(value: &[u8]) -> Contains {
        Contains::of(value, false)
    }

    /// The same for `@>`.
    pub fn at_top(value: &[u8]) -> Contains {
        Contains::of(value, true)
    }

    fn of(value: &[u8], is_at_top: bool) -> Contains {
        let value = Wanted::new(value.trim_ascii());
        let bytes = value.sign(!is_at_top);
        let sign = |bytes: Vec<u8>| {
            let escaped: String = String::from_utf8_lossy(&bytes).chars().flat_map(|char| matches!(char, '%' | '_' | '!').then_some('!').into_iter().chain([char])).collect();
            Pattern::new(&format!("%{escaped}%"), Some('!'), false)
        };
        // With a backslash, a string can be written in other ways.
        let slash = bytes.as_ref().filter(|bytes| bytes[0] == b'"').map(|_| b"\\".to_vec());
        Contains { signs: bytes.into_iter().chain(slash).map(sign).collect(), value, is_at_top }
    }

    /// A simple version.
    pub fn apply(&self, text: &[u8]) -> bool {
        if !self.is_at_top {
            return any_value(text, &mut |first, value| self.value.can_start_with(first) && self.value.is_in(value(), false));
        }
        let text = text.trim_ascii();
        // Where it's null, there's no text at all.
        if text.is_empty() {
            return false;
        }
        // As a special case, an array also has the simple values in it.
        let is_simple = !matches!(self.value, Wanted::Array(_) | Wanted::Object(_));
        self.value.is_in(text, true) || is_simple && text[0] == b'[' && parts(text, Shape::Array).iter().any(|(_, value)| self.value.is_in(value, true))
    }

    pub fn is_at_top(&self) -> bool {
        self.is_at_top
    }

    /// See [`TextFn`](crate::text::TextFn).
    pub fn kernel(&self) -> Function {
        let mut f = Builder::new();
        let (input, left, out, _) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
        let unusual = f.label();
        if !self.signs.is_empty() {
            let next = f.place_here();
            f.branch_zero(left, unusual);
            let (first, rest) = f.ldp_x(input, 0);
            let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: input };
            for sign in &self.signs {
                let has_it = search::matches(&mut f, text, sign);
                f.branch_not_zero(has_it, unusual);
            }
            let no = f.mov_x_imm(0);
            f.str_w(no, out, 0);
            for (pointer, by) in [(input, size_of::<crate::Bytes>()), (out, 4)] {
                let after = f.add_p_imm(pointer, by);
                f.set(pointer, after);
            }
            let fewer = f.sub_x_imm(left, 1);
            f.set(left, fewer);
            f.jump(next);
        }
        f.place(unusual);
        let left = f.get(left);
        f.ret(left);
        f.finish()
    }
}

impl fmt::Display for Contains {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.value)
    }
}

/// As JSON again.
impl fmt::Display for Wanted {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let string = |text: &[u8]| String::from_utf8_lossy(&simple(text)).into_owned();
        match self {
            Wanted::Word(word) => write!(f, "{}", String::from_utf8_lossy(word)),
            Wanted::Text(text) => write!(f, "{}", string(text)),
            Wanted::Whole(number) => write!(f, "{number}"),
            Wanted::Float(bits) => write!(f, "{:?}", f64::from_bits(*bits)),
            Wanted::Array(values) => write!(f, "[{}]", values.iter().map(|value| value.to_string()).collect::<Vec<_>>().join(", ")),
            Wanted::Object(values) => write!(f, "{{{}}}", values.iter().map(|(key, value)| format!("{}: {value}", string(key))).collect::<Vec<_>>().join(", ")),
        }
    }
}
