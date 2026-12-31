//! Turns what a query knows about the rows that it needs into SQL for the server.
//!
//! The engine looks at every row again. So the server may return more rows than needed, but never fewer: a condition is only passed on if everything that matches it for us also matches it there. What's
//! different there is left out, or written in another way.
//!
//! - **Numbers** are compared in the same way, also infinite dates and `NaN`. But a constant can be something that the server doesn't have for a type, and then the next value that it has is just as good.
//! - **Texts** are compared by their bytes, and the server often goes by a language. `COLLATE "C"` makes both the same. For `=`, that isn't needed: whatever has the same bytes is equal in all of them.
//! - **Constants are never a part of the SQL.** They are parameters, so nothing in there needs care.

use crate::{
    Format, Parameter,
    catalog::{Order, RemoteColumn},
    kernels::{DAYS, Kind, MICROSECONDS},
    types::{Reading, Sent, quoted},
};
use extension::{ColumnType, Comparison, Condition, Hints, KeyCondition, NullCondition, TextCondition, TextEnd, TextKeyCondition, TextRange, Type, calendar, from_float_order};
use std::sync::Arc;

/// With more keys than this, the server needs more time for them than it takes to send the rows of a range. Their smallest and largest one still count.
pub(crate) const MOST_KEYS: usize = 50_000;

/// The first and the last date and timestamp of PostgreSQL, in days and microseconds since 1970. Our own last timestamp comes before the one there.
const DATES: [i64; 2] = [-2_440_588, 2_145_042_905];
const FIRST_TIMESTAMP: i64 = -210_866_803_200_000_000;

/// Conditions that all have to be true, as the server gets them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    /// Whether some rows can pass that shouldn't. That's fine as long as somebody looks at them again.
    is_rough: bool,
    /// Where a constant belongs, there's `$1` and so on.
    conditions: Vec<String>,
    constants: Vec<Constant>,
    /// No row matches, so nobody has to ask.
    pub is_never: bool,
}

/// A parameter of a query, with the number of its type in `pg_type`.
#[derive(Clone, Debug, PartialEq)]
struct Constant {
    ty: u32,
    format: Format,
    value: Vec<u8>,
}

impl Filter {
    /// `column` has everything about a column by its number in the hints. Without `is_utf8`, the server has another order for texts, and doesn't know all characters.
    pub fn new<'a>(hints: &Hints, is_utf8: bool, column: impl Fn(usize) -> (&'a RemoteColumn, &'a Reading)) -> Filter {
        let mut filter = Filter::default();
        let mut has_keys = vec![];
        for KeyCondition { column: number, numbers } in &hints.key_conditions {
            let (remote, reading) = column(*number);
            let of = Numbers::new(remote, reading).filter(|_| numbers.len() <= MOST_KEYS);
            filter.is_rough |= of.is_none();
            if let Some(of) = of {
                // Then all other conditions are about these, and don't have to be passed on.
                let others: Vec<&Condition> = hints.conditions.iter().filter(|condition| condition.column == *number).collect();
                let numbers: Vec<i64> = numbers.iter().copied().filter(|number| others.iter().all(|condition| condition.op.holds(*number, condition.constant))).collect();
                filter.add_keys(&of, &numbers);
                has_keys.push(*number);
            }
        }
        for TextKeyCondition { column: number, texts } in &hints.text_key_conditions {
            let (remote, reading) = column(*number);
            let of = Texts::new(remote, reading, is_utf8).filter(|_| texts.len() <= MOST_KEYS);
            filter.is_rough |= of.is_none();
            if let Some(of) = of {
                let others: Vec<&TextCondition> = hints.text_conditions.iter().filter(|condition| condition.column == *number).collect();
                let texts: Vec<Arc<[u8]>> = texts.iter().filter(|text| others.iter().all(|condition| condition.range.contains(text) != condition.negated)).cloned().collect();
                if filter.add_text_keys(&of, &texts) {
                    has_keys.push(*number);
                }
            }
        }
        let same = |a: &Condition, b: &Condition| (a.column, a.op, a.constant) == (b.column, b.op, b.constant);
        // What's known about a whole table and about its rows that are left is often the same.
        let different = hints.conditions.iter().enumerate().filter(|(number, condition)| !hints.conditions[..*number].iter().any(|other| same(other, condition)));
        for condition in different.map(|(_, condition)| condition).filter(|condition| !has_keys.contains(&condition.column)) {
            // That's how the engine says that nothing matches, whatever the column is.
            if (condition.op, condition.constant) == (Comparison::Lt, i64::MIN) {
                filter.is_never = true;
            }
            let (remote, reading) = column(condition.column);
            match Numbers::new(remote, reading) {
                Some(of) => filter.add_comparison(&of, condition),
                None => filter.is_rough = true,
            }
        }
        for TextCondition { range, negated, column: number } in hints.text_conditions.iter().filter(|condition| !has_keys.contains(&condition.column)) {
            let (remote, reading) = column(*number);
            let Some(of) = Texts::new(remote, reading, is_utf8) else {
                filter.is_rough = true;
                continue;
            };
            // An index in any order can find a single text, but not a range of them.
            if !*negated && let Some(text) = only(range) && filter.add_text_keys(&of, std::slice::from_ref(text)) {
                continue;
            }
            filter.add_range(&of, range, *negated);
        }
        for NullCondition { column: number, is_null } in &hints.null_conditions {
            // That's the same for all types, also for those where nothing else is passed on.
            let (remote, _) = column(*number);
            match is_null {
                true if remote.is_never_null => filter.is_never = true,
                true => filter.conditions.push(format!("{} IS NULL", quoted(&remote.name))),
                false => filter.add_not_null(&quoted(&remote.name), !remote.is_never_null),
            }
        }
        filter
    }

    pub fn is_empty(&self) -> bool {
        self.conditions.is_empty() && !self.is_never
    }

    /// The same if something was left out.
    pub fn roughly(self) -> Filter {
        Filter { is_rough: true, ..self }
    }

    /// Whether exactly the rows pass that should. Then the server can do more with them than just sending them, because nobody has to look at them again.
    pub fn is_exact(&self) -> bool {
        self.is_never || !self.is_rough
    }

    /// How many bytes its constants take.
    pub fn memory(&self) -> usize {
        self.constants.iter().map(|constant| constant.value.len()).sum()
    }

    /// For a `WHERE`.
    pub fn conditions(&self) -> &[String] {
        &self.conditions
    }

    pub fn parameters(&self) -> Vec<Parameter<'_>> {
        self.constants.iter().map(|constant| Parameter { ty: constant.ty, format: constant.format, value: Some(&constant.value) }).collect()
    }

    /// Adds a constant, and returns what stands for it.
    fn constant(&mut self, ty: u32, format: Format, value: Vec<u8>) -> String {
        self.constants.push(Constant { ty, format, value });
        format!("${}", self.constants.len())
    }

    fn add_comparison(&mut self, of: &Numbers, condition: &Condition) {
        let (op, constant) = match of.narrowed(condition) {
            Narrowed::All => {
                // The server can have larger decimals than fit in here.
                self.is_rough |= of.is_open;
                return self.add_not_null(&of.sql, of.is_nullable);
            }
            Narrowed::None => return self.is_never = true,
            Narrowed::To(op, constant) => (op, constant),
        };
        let constant = self.constant(of.ty, of.format(), of.encoded(constant));
        self.conditions.push(format!("{} {} {constant}", of.sql, written(op)));
    }

    /// No condition is true for a null.
    fn add_not_null(&mut self, sql: &str, is_nullable: bool) {
        let condition = format!("{sql} IS NOT NULL");
        if is_nullable && !self.conditions.contains(&condition) {
            self.conditions.push(condition);
        }
    }

    fn add_keys(&mut self, of: &Numbers, keys: &[i64]) {
        let keys: Vec<Vec<u8>> = keys.iter().filter(|key| of.has(**key)).map(|key| of.encoded(*key)).collect();
        self.add_list(&of.sql, [of.ty, of.array], of.format(), keys);
    }

    /// Whether it could.
    fn add_text_keys(&mut self, of: &Texts, texts: &[Arc<[u8]>]) -> bool {
        let Some(keys) = texts.iter().map(|text| of.key(text)).collect::<Option<Vec<_>>>() else {
            self.is_rough = true;
            return false;
        };
        self.is_rough |= of.is_loose || of.ty == 1042 && texts.iter().any(|text| text.ends_with(b" "));
        self.add_list(&of.equal, [of.ty, of.array], Format::Binary, keys.into_iter().flatten().collect());
        true
    }

    fn add_list(&mut self, sql: &str, [ty, array]: [u32; 2], format: Format, mut keys: Vec<Vec<u8>>) {
        match keys.len() {
            0 => self.is_never = true,
            1 => {
                let key = self.constant(ty, format, keys.remove(0));
                self.conditions.push(format!("{sql} = {key}"));
            }
            _ => {
                let list = if format == Format::Text { [&b"{"[..], &keys.join(&b','), b"}"].concat() } else { list(ty, &keys) };
                let list = self.constant(array, format, list);
                self.conditions.push(format!("{sql} = ANY ({list})"));
            }
        }
    }

    fn add_range(&mut self, of: &Texts, TextRange { from, to }: &TextRange, negated: bool) {
        let mut parts = vec![];
        for (end, is_start) in [(from, true), (to, false)] {
            let Some(TextEnd { text, included }) = end else { continue };
            // Which texts are inside, and which ones outside.
            let (text, ops) = match of.end(text) {
                End::Same(text) => (text, match (is_start, *included) {
                    (true, true) => [">=", "<"],
                    (true, false) => [">", "<="],
                    (false, true) => ["<=", ">"],
                    (false, false) => ["<", ">="],
                }),
                // Nothing is between both, so it makes no difference whether it was included.
                End::Next(text) => (text, if is_start { [">=", "<"] } else { ["<", ">="] }),
                // All texts come before this one.
                End::Last if is_start && !negated => return self.is_never = true,
                End::Last if is_start => return self.add_not_null(&of.name, of.is_nullable),
                End::Last => continue,
                End::Unknown => {
                    self.is_rough = true;
                    // Without one of its ends, a range is only larger. But then, less is outside of it.
                    if negated {
                        return;
                    }
                    continue;
                }
            };
            parts.push((ops[negated as usize], text));
        }
        let parts: Vec<String> = parts.into_iter().map(|(op, text)| format!("{} {op} {}", of.ordered, self.constant(of.ordered_ty, Format::Binary, text))).collect();
        match parts.len() {
            // Every text is in it, so none is outside.
            0 if negated => self.is_never = true,
            0 => self.add_not_null(&of.name, of.is_nullable),
            _ if negated => self.conditions.push(format!("({})", parts.join(" OR "))),
            _ => self.conditions.extend(parts),
        }
    }
}

/// If there's a single text in a range, that one.
pub(crate) fn only(range: &TextRange) -> Option<&Arc<[u8]>> {
    match (&range.from, &range.to) {
        (Some(from), Some(to)) if from.included && to.included && from.text == to.text => Some(&from.text),
        _ => None,
    }
}

fn written(op: Comparison) -> &'static str {
    match op {
        Comparison::Eq => "=",
        Comparison::Ne => "<>",
        Comparison::Lt => "<",
        Comparison::Le => "<=",
        Comparison::Gt => ">",
        Comparison::Ge => ">=",
    }
}

/// An array as the server takes it: one dimension, no nulls, the type, how many there are, that they are counted from 1, and then each of them after its size.
fn list(ty: u32, values: &[Vec<u8>]) -> Vec<u8> {
    let head = [1, 0, ty as i32, values.len() as i32, 1];
    let values = values.iter().flat_map(|value| (value.len() as i32).to_be_bytes().into_iter().chain(value.iter().copied()));
    head.into_iter().flat_map(i32::to_be_bytes).chain(values).collect()
}

/// A column with numbers, and how to compare it.
struct Numbers {
    sql: String,
    /// The type of a constant, and of a list of them.
    ty: u32,
    array: u32,
    as_sent: AsSent,
    /// Which of our numbers can be in there, as ranges in their order.
    values: Vec<[i64; 2]>,
    /// There can be more than fits in 64 bits.
    is_open: bool,
    is_nullable: bool,
}

/// How a number is sent.
#[derive(Clone, Copy)]
enum AsSent {
    /// With so many bytes.
    Whole(usize),
    Boolean,
    Date,
    Timestamp,
    /// It's the order of a float with so many bits.
    Float(ColumnType),
    /// As text, with so many digits after the point.
    Decimal(u8),
}

enum Narrowed {
    /// It's true for all values.
    All,
    None,
    To(Comparison, i64),
}

impl Numbers {
    /// `None` if the column has something else.
    fn new(column: &RemoteColumn, reading: &Reading) -> Option<Numbers> {
        let Sent::Value(kind) = reading.sent else { return None };
        let of = |ty, array, as_sent, values: Vec<[i64; 2]>| Some(Numbers { sql: quoted(&column.name) + reading.cast, ty, array, as_sent, values, is_open: false, is_nullable: !column.is_never_null });
        // Also the two that are infinite.
        let with_infinite = |[first, last]: [i64; 2]| {
            let infinity = reading.ty.infinity().expect("it's a date or a timestamp");
            vec![[-infinity; 2], [first, last], [infinity; 2]]
        };
        match (kind, reading.from.0) {
            (Kind::Number { bytes: 2 }, _) => of(21, 1005, AsSent::Whole(2), vec![[i16::MIN as i64, i16::MAX as i64]]),
            (Kind::Number { .. }, 700 | 701) => {
                let stored = reading.ty.stored();
                let largest = stored.infinity() + 1;
                let (ty, array) = if stored == ColumnType::Int32 { (700, 1021) } else { (701, 1022) };
                of(ty, array, AsSent::Float(stored), vec![[-stored.infinity(), largest]])
            }
            (Kind::Number { bytes: 4 }, _) => of(23, 1007, AsSent::Whole(4), vec![[i32::MIN as i64, i32::MAX as i64]]),
            (Kind::Number { .. }, _) => of(20, 1016, AsSent::Whole(8), vec![[i64::MIN, i64::MAX]]),
            (Kind::Boolean, _) => of(16, 1000, AsSent::Boolean, vec![[0, 1]]),
            (Kind::Date, _) => of(1082, 1182, AsSent::Date, with_infinite(DATES)),
            (Kind::Timestamp, ty) => of(ty, if ty == 1184 { 1185 } else { 1115 }, AsSent::Timestamp, with_infinite([FIRST_TIMESTAMP, i64::MAX - 1])),
            (Kind::Time, _) => of(1083, 1183, AsSent::Whole(8), vec![[0, calendar::DAY]]),
            (Kind::Decimal { digits, scale, .. }, _) => {
                let largest = 10i64.checked_pow(digits as u32).map_or(i64::MAX, |limit| limit - 1);
                let first = if digits > 18 { i64::MIN } else { -largest };
                of(1700, 1231, AsSent::Decimal(scale), vec![[first, largest]]).map(|numbers| Numbers { is_open: digits > 18, ..numbers })
            }
            (Kind::Bytes | Kind::Uuid, _) => None,
        }
    }

    fn has(&self, number: i64) -> bool {
        self.values.iter().any(|[first, last]| (*first..=*last).contains(&number))
    }

    /// The same condition about a number that the column can have.
    fn narrowed(&self, Condition { op, constant, .. }: &Condition) -> Narrowed {
        use Comparison::*;
        let [first, last] = [self.values[0][0], self.values[self.values.len() - 1][1]];
        let (op, number) = if self.has(*constant) {
            (*op, *constant)
        } else {
            let before = self.values.iter().rev().map(|[_, last]| *last).find(|last| last < constant);
            let after = self.values.iter().map(|[first, _]| *first).find(|first| first > constant);
            match (op, before, after) {
                (Eq, ..) | (Lt | Le, None, _) | (Gt | Ge, _, None) => return Narrowed::None,
                (Ne, ..) => return Narrowed::All,
                (Lt | Le, Some(before), _) => (Le, before),
                (Gt | Ge, _, Some(after)) => (Ge, after),
            }
        };
        match op {
            Ge if number == first => Narrowed::All,
            Le if number == last => Narrowed::All,
            // Beyond these, there may still be some that don't fit in 64 bits.
            Lt if number == first && !self.is_open => Narrowed::None,
            Gt if number == last && !self.is_open => Narrowed::None,
            _ => Narrowed::To(op, number),
        }
    }

    fn format(&self) -> Format {
        if let AsSent::Decimal(_) = self.as_sent { Format::Text } else { Format::Binary }
    }

    fn encoded(&self, number: i64) -> Vec<u8> {
        match self.as_sent {
            AsSent::Whole(bytes) => number.to_be_bytes()[8 - bytes..].to_vec(),
            AsSent::Boolean => vec![number as u8],
            AsSent::Date => {
                let days = if number == i32::MAX as i64 { i32::MAX } else if number == -i32::MAX as i64 { i32::MIN } else { (number - DAYS) as i32 };
                days.to_be_bytes().to_vec()
            }
            AsSent::Timestamp => {
                let time = if number == i64::MAX { i64::MAX } else if number == -i64::MAX { i64::MIN } else { number - MICROSECONDS };
                time.to_be_bytes().to_vec()
            }
            AsSent::Float(ty) => {
                // Our largest one stands for `NaN`, but another one is usual there.
                let is_nan = number > ty.infinity();
                let bits = from_float_order(number, ty);
                if ty == ColumnType::Int32 { if is_nan { f32::NAN.to_bits() } else { bits as u32 }.to_be_bytes().to_vec() } else { if is_nan { f64::NAN.to_bits() } else { bits as u64 }.to_be_bytes().to_vec() }
            }
            AsSent::Decimal(scale) => format!("{number}e-{scale}").into_bytes(),
        }
    }
}

/// A column with texts, or something else with bytes.
struct Texts {
    name: String,
    is_nullable: bool,
    /// For `=`. If it `is_loose`, that can also be true for texts with other bytes.
    equal: String,
    is_loose: bool,
    /// For everything else, where the order is the one of the bytes.
    ordered: String,
    /// The type of a constant for `=`, of a list of them, and of one for everything else.
    ty: u32,
    array: u32,
    ordered_ty: u32,
    holds: Holds,
}

#[derive(Clone, Copy, PartialEq)]
enum Holds {
    Texts,
    /// Its server has another encoding. Then only ASCII is certainly the same, and nobody knows the order.
    OtherTexts,
    Bytes,
    /// As text, with small letters. The order of the bytes is the same as that of the texts.
    Uuids,
}

/// Where a range of texts starts or ends.
enum End {
    Same(Vec<u8>),
    /// The server can't have this text, and this is the first one after it that it can have.
    Next(Vec<u8>),
    /// The same, but there's none after it.
    Last,
    Unknown,
}

impl Texts {
    fn new(column: &RemoteColumn, reading: &Reading, is_utf8: bool) -> Option<Texts> {
        let Sent::Value(kind @ (Kind::Bytes | Kind::Uuid)) = reading.sent else { return None };
        let name = quoted(&column.name);
        let holds = if is_utf8 { Holds::Texts } else { Holds::OtherTexts };
        let by_bytes = |sql: &str| format!("{sql} COLLATE \"C\"");
        let is_loose = column.order == Order::Loose && matches!(column.ty.number, 25 | 1042 | 1043);
        let of = |equal: String, ordered, ty, array, holds| {
            Some(Texts { name: name.clone(), is_nullable: !column.is_never_null, equal, is_loose, ordered, ty, array, ordered_ty: if ty == 1042 { 25 } else { ty }, holds })
        };
        match (kind, column.ty.number) {
            (Kind::Uuid, _) => of(name.clone(), name.clone(), 2950, 2951, Holds::Uuids),
            (_, 17) => of(name.clone(), name.clone(), 17, 1001, Holds::Bytes),
            // An index only helps without a collation. If the column goes by bytes anyway, that's always possible.
            (_, 25 | 1043) => of(name.clone(), if column.order == Order::Bytes { name.clone() } else { by_bytes(&name) }, 25, 1009, holds),
            // Spaces at the end don't count there, and ours doesn't have them. So more can be equal, but never less. For the order, constants are a `text`, because a `char(n)` would lose its spaces.
            (_, 1042) => of(name.clone(), by_bytes(&format!("{name}::text")), 1042, 1014, holds),
            // Everything that's shown as text.
            _ => {
                let text = by_bytes(&format!("{name}::text"));
                of(text.clone(), text, 25, 1009, holds)
            }
        }
        .filter(|_| matches!(reading.ty, Type::Text | Type::Json | Type::Blob))
    }

    /// A text as the server gets it. The inner one is `None` if no value can be equal to it, and the outer one if we can't say.
    fn key(&self, text: &[u8]) -> Option<Option<Vec<u8>>> {
        match self.holds {
            Holds::Bytes => Some(Some(text.to_vec())),
            Holds::Uuids => Some(uuid(text).map(|bytes| bytes.to_vec())),
            // No text has a zero in it there.
            _ if str::from_utf8(text).is_err() || text.contains(&0) => Some(None),
            Holds::OtherTexts if !text.is_ascii() => None,
            _ => Some(Some(text.to_vec())),
        }
    }

    /// The same for an end of a range.
    fn end(&self, text: &[u8]) -> End {
        match self.holds {
            Holds::OtherTexts => End::Unknown,
            Holds::Bytes => End::Same(text.to_vec()),
            Holds::Uuids => uuid(text).map_or(End::Unknown, |bytes| End::Same(bytes.to_vec())),
            Holds::Texts if possible(text) == text.len() => End::Same(text.to_vec()),
            Holds::Texts => next_text(text).map_or(End::Last, End::Next),
        }
    }
}

/// How many bytes at the start of a text can be a text in PostgreSQL.
fn possible(text: &[u8]) -> usize {
    let text = &text[..text.iter().position(|byte| *byte == 0).unwrap_or(text.len())];
    str::from_utf8(text).map_or_else(|error| error.valid_up_to(), str::len)
}

/// The first text that comes after something that isn't one. `None` if there's none.
fn next_text(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut len = possible(bytes);
    loop {
        // It starts like this, and goes on with the first character that comes after the rest. Characters have the same order as their bytes.
        let (start, rest) = bytes.split_at(len);
        let is_before = |number: u32| char::from_u32(number).is_none_or(|char| char.encode_utf8(&mut [0; 4]).as_bytes() < rest);
        let (mut least, mut most) = (1, char::MAX as u32 + 1);
        while least < most {
            let middle = (least + most) / 2;
            // Those in the middle that aren't characters are like the first one after them.
            let number = if (0xd800..0xe000).contains(&middle) { 0xe000 } else { middle };
            if is_before(number) { least = middle + 1 } else { most = middle }
        }
        if let Some(next) = (least..=char::MAX as u32).find_map(char::from_u32) {
            return Some([start, next.encode_utf8(&mut [0; 4]).as_bytes()].concat());
        }
        // Nothing comes after these bytes, so it's the last character before them that has to be another one.
        len = str::from_utf8(start).expect("it's the part that is text").char_indices().next_back()?.0;
    }
}

/// The bytes of a UUID that's written as we write them.
fn uuid(text: &[u8]) -> Option<[u8; 16]> {
    if text.len() != 36 || [8, 13, 18, 23].iter().any(|place| text[*place] != b'-') || text.iter().any(u8::is_ascii_uppercase) {
        return None;
    }
    let digits: Vec<u8> = text.iter().enumerate().filter(|(place, _)| ![8, 13, 18, 23].contains(place)).map(|(_, digit)| (*digit as char).to_digit(16).map(|digit| digit as u8)).collect::<Option<_>>()?;
    let bytes: Vec<u8> = digits.chunks(2).map(|pair| pair[0] << 4 | pair[1]).collect();
    bytes.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If a range of texts ends within a character, the server gets the next one that it knows.
    #[test]
    fn texts_that_follow() {
        for (text, expected) in [
            (&b"ab\xc3"[..], "ab\u{c0}"),
            (b"ab\xc3\xc0", "ab\u{100}"),
            (b"\xdf\xff", "\u{800}"),
            (b"\xed\xa0\x80", "\u{e000}"),
            (b"\xef\xbf\xc0", "\u{10000}"),
            (b"a\0b", "a\u{1}"),
            (b"a\0", "a\u{1}"),
            (b"ab\xff", "ac"),
            (b"a\xed\x9f\xbf\xff", "a\u{e000}"),
            (b"a\xf4\x8f\xbf\xbf\xff", "b"),
        ] {
            let next = next_text(text).unwrap();
            assert_eq!(str::from_utf8(&next), Ok(expected), "{text:?}");
            assert!(next[..] > *text);
        }
        assert_eq!(next_text(b"\xff"), None);
        assert_eq!(next_text("\u{10ffff}\u{10ffff}".as_bytes().iter().chain(b"\xff").copied().collect::<Vec<_>>().as_slice()), None);
        assert_eq!(uuid(b"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11").unwrap()[..2], [0xa0, 0xee]);
        assert!([&b"A0EEBC99-9c0b-4ef8-bb6d-6bb9bd380a11"[..], b"a0eebc99", b"g0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"].iter().all(|text| uuid(text).is_none()));
    }
}
