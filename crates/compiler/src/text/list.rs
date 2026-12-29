//! Lists of values with the same type. Each one is a single range of bytes, at any address, so to the rest of the engine it's the same as a string:
//!
//! ```text
//! 0          how many values there are, in 31 bits. The highest one says whether there are nulls
//! 4          an entry for each value. Numbers: the value itself, with 4 or 8 bytes as in a column
//!                                     Others:  where its bytes end, with 4 bytes, counted from the start of the list
//! 4 + n * w  only if there are nulls: a bit for each value, which is set if it isn't null, in whole bytes
//! after it   the bytes of texts and of lists, one right after the other
//! ```
//!
//! ```text
//! [7, NULL]    → 80000002 | 00000007 00000000 | 01
//! ['ab', 'c']  → 00000002 | 0000000e 0000000f | 61 62 63
//! ```
//!
//! There's only one way to write each list, so two of them are the same if their bytes are: null is 0 or has no bytes, unused bits are 0, and floats have no
//! sign if they are zero or NaN. An empty string stands for an empty list wherever a value is null, because it has 0 values as well.
//!
//! The first 4 bytes of a string are always next to its length, so how many values there are is known without looking at the list itself.

mod concat;
mod find;
mod fold;
mod gather;
mod items;
mod look;
mod make;
mod order;
mod ranges;
mod series;
mod sort;
mod two;

use super::{ConstantText, NEW_TEXT_SLACK, Text, TextVars, WorkSize, intervals::unpacked};
pub use concat::{Joined, SplitItems};
pub use fold::Fold;
pub use gather::{GatherFn, GatherState, gather, gathered_size};
pub use items::{item, kernel as item_kernel};
pub use look::{ListVars, add_entries, bit};
pub use make::kernel as make_kernel;
pub use ranges::{RANGES_SLACK, RangesFn, RangesKind, RangesState, SameFn, ranges, ranges_size, same};
pub use series::{simple as simple_series, write as write_series};
pub use sort::ListOrder;
pub use two::OfVectors;
use crate::{Bounds, ColumnType, Comparison, Type, float_order, from_float_order, write_interval, write_value};
use backend::{Builder, P, Val, Var, X};
use std::{fmt, ops::Range};

/// If it's set, there are nulls.
pub const HAS_NULLS: u32 = 1 << 31;

/// Before the entries.
const START: usize = 4;

/// Of the entry of a text or a list.
const END_WIDTH: usize = 4;

/// The most values that `ARRAY[...]` can have if some of them aren't constants, because each one has code of its own.
pub const MOST_MADE: usize = 1000;

/// A value of a list that isn't null.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item<'a> {
    /// What stands for it.
    Number(i64),
    /// Of a text, or of a list again.
    Bytes(&'a [u8]),
}

/// A list, for looking at it outside of generated code.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct List<'a> {
    of: Type,
    bytes: &'a [u8],
}

/// The type of the values if it's a list.
pub fn values_of(ty: Type) -> Option<Type> {
    if let Type::List(of) = ty { Some(*of) } else { None }
}

/// How many values a list has, or 0 for an empty text.
pub fn count_of(list: &Text) -> u32 {
    (list.first >> 32) as u32 & !HAS_NULLS
}

pub fn entry_width(of: Type) -> usize {
    if of.is_text() { END_WIDTH } else { of.stored().width() }
}

impl<'a> List<'a> {
    /// `of` is the type of its values.
    pub fn new(of: Type, bytes: &'a [u8]) -> List<'a> {
        List { of, bytes }
    }

    fn word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.bytes[at..at + 4].try_into().expect("these are 4 bytes"))
    }

    pub fn len(&self) -> usize {
        if self.bytes.is_empty() { 0 } else { (self.word(0) & !HAS_NULLS) as usize }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn has_nulls(&self) -> bool {
        !self.bytes.is_empty() && self.word(0) & HAS_NULLS != 0
    }

    /// `None` if it's null, or if there are fewer values.
    pub fn get(&self, number: usize) -> Option<Item<'a>> {
        if number >= self.len() {
            return None;
        }
        let bits = START + self.len() * entry_width(self.of);
        if self.has_nulls() && self.bytes[bits + number / 8] >> (number % 8) & 1 == 0 {
            return None;
        }
        let entry = START + number * entry_width(self.of);
        Some(match self.of.stored() {
            ColumnType::Int32 => Item::Number(self.word(entry) as i32 as i64),
            ColumnType::Int64 => Item::Number(i64::from_le_bytes(self.bytes[entry..entry + 8].try_into().expect("these are 8 bytes"))),
            ColumnType::Text => {
                let first = bits + if self.has_nulls() { self.len().div_ceil(8) } else { 0 };
                let start = if number == 0 { first } else { self.word(entry - END_WIDTH) as usize };
                Item::Bytes(&self.bytes[start..self.word(entry) as usize])
            }
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = Option<Item<'a>>> + use<'a> {
        let list = *self;
        (0..self.len()).map(move |number| list.get(number))
    }
}

/// Writes a list. Not faster than generated code, but the same.
pub fn list_of(of: Type, items: &[Option<Item>]) -> Vec<u8> {
    let has_nulls = items.contains(&None);
    let mut list = (items.len() as u32 | if has_nulls { HAS_NULLS } else { 0 }).to_le_bytes().to_vec();
    let mut end = START + items.len() * entry_width(of) + if has_nulls { items.len().div_ceil(8) } else { 0 };
    for item in items {
        match item {
            Some(Item::Bytes(bytes)) => end += bytes.len(),
            Some(Item::Number(number)) => {
                list.extend(&same_float(*number, of).to_le_bytes()[..entry_width(of)]);
                continue;
            }
            None if !of.is_text() => {
                list.extend(&[0; 8][..entry_width(of)]);
                continue;
            }
            None => {}
        }
        list.extend(u32::try_from(end).expect("a list has less than 4 GB").to_le_bytes());
    }
    if has_nulls {
        list.extend(items.chunks(8).map(|items| items.iter().rev().fold(0, |bits, item| bits << 1 | item.is_some() as u8)));
    }
    items.iter().flatten().for_each(|item| if let Item::Bytes(bytes) = item { list.extend(*bytes) });
    list
}

/// Of all floats that are the same, always the same one. Everything else stays as it is.
pub fn same_float(number: i64, ty: Type) -> i64 {
    if ty.is_float() { from_float_order(float_order(number, ty.stored()), ty.stored()) } else { number }
}

/// What a list or one of its values looks like, as in DuckDB: `[1, NULL]`, `[a, 'b, c']`.
pub fn write_list(f: &mut dyn fmt::Write, list: List) -> fmt::Result {
    f.write_char('[')?;
    for (number, item) in list.iter().enumerate() {
        if number > 0 {
            f.write_str(", ")?;
        }
        match (item, list.of) {
            (None, _) => f.write_str("NULL")?,
            (Some(Item::Bytes(bytes)), Type::List(of)) => write_list(f, List::new(*of, bytes))?,
            (Some(Item::Bytes(bytes)), Type::Text) => write_quoted(f, &String::from_utf8_lossy(bytes))?,
            (Some(Item::Bytes(bytes)), Type::Interval(_)) => {
                let mut text = String::new();
                write_interval(&mut text, unpacked(bytes))?;
                write_quoted(f, &text)?;
            }
            (Some(Item::Bytes(bytes)), _) => f.write_str(&String::from_utf8_lossy(bytes))?,
            (Some(Item::Number(number)), of) => {
                let mut text = String::new();
                write_value(&mut text, number, of)?;
                write_quoted(f, &text)?;
            }
        }
    }
    f.write_char(']')
}

/// What a text looks like within a list or a struct. It only has quotes if it could be mistaken for something else without them.
pub fn write_quoted(f: &mut dyn fmt::Write, text: &str) -> fmt::Result {
    let is_space = |byte: Option<&u8>| byte.is_some_and(|byte| matches!(byte, b' ' | 9..=13));
    let (first, last) = (text.as_bytes().first(), text.as_bytes().last());
    let is_plain = !text.is_empty() && !is_space(first) && !is_space(last) && !text.eq_ignore_ascii_case("null") && !text.contains(['"', '\'', '(', ')', ',', ':', '=', '[', '\\', ']', '{', '}']);
    if is_plain {
        return f.write_str(text);
    }
    f.write_str(&quoted(text))
}

/// The same with quotes in any case, as for the name of a field.
pub fn quoted(text: &str) -> String {
    let mut quoted = String::from("'");
    for char in text.chars() {
        quoted.extend(matches!(char, '\'' | '\\').then_some('\\'));
        quoted.push(char);
    }
    quoted + "'"
}

/// Something that a list can have, as a constant.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ConstantItem {
    Number(i64),
    Bytes(ConstantText),
}

impl ConstantItem {
    /// The number has to be the one that a list has for it, which only matters for floats.
    pub fn new(item: Item) -> ConstantItem {
        match item {
            Item::Number(number) => ConstantItem::Number(number),
            Item::Bytes(bytes) => ConstantItem::Bytes(ConstantText::new(bytes)),
        }
    }

    fn item(&self) -> Item<'_> {
        match self {
            ConstantItem::Number(number) => Item::Number(*number),
            ConstantItem::Bytes(bytes) => Item::Bytes(bytes.bytes()),
        }
    }
}

/// A function of a list, with constants for everything else.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ListFunction {
    /// The type of its values.
    pub of: Type,
    pub kind: ListKind,
}

/// Places are counted from 1, or from the end if they're negative. There's never anything at 0.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ListKind {
    /// How many values it has, also counting nulls.
    Length,
    HasNulls,
    /// Whether there's a value at a place that isn't null.
    Has(i64),
    /// That value. If there's none, it's 0, or has no bytes.
    Get(i64),
    /// A list of the values from one place up to another, both of which count.
    Slice(i64, i64),
    /// Whether `constant op value` is true for any of its values that aren't null.
    Any(Comparison, ConstantItem),
    /// The first place where it is, or 0.
    Position(ConstantItem),
    /// The first place with a null, or 0.
    FirstNull,
    /// The first place with anything else, or 0.
    FirstPresent,
    /// The place of a value that comes most often, or 0. Values that are the same have to be next to each other.
    LongestRun,
    /// A single value from all of them.
    Fold(Fold),
    /// All values in another order.
    Sorted(ListOrder),
    /// The last value comes first.
    Turned,
    /// The values are lists themselves, and this has the values of all of them.
    Flat,
    /// A text whose order is the one of the list, see [`order`]. The list itself can come after it.
    SortKey { with_list: bool },
    /// The list at the end of that.
    OfSortKey,
    /// The list of what `array_agg` has collected, see [`items`].
    OfItems,
    /// The texts of a list as a single one.
    Joined(Joined),
    /// This is about a text: its parts, as if `array_agg` had collected them.
    SplitItems(SplitItems),
}

/// What some functions need to know about a list. Another list where that's the same is just as good for them, and can have far fewer values.
#[derive(Clone, Debug, PartialEq)]
pub enum Needs {
    All,
    /// Only how many values there are.
    Count,
    /// So many values from the start, or from the end.
    First(usize),
    Last(usize),
    /// Whether it has a value, and with `or_null` also whether it has nulls if it doesn't.
    Found { wanted: ConstantItem, or_null: bool },
    HasNulls,
}

impl Needs {
    /// For functions that need either of both.
    pub fn and(self, other: Needs) -> Needs {
        match (self, other) {
            (a, b) if a == b => a,
            (Needs::First(a), Needs::First(b)) => Needs::First(a.max(b)),
            (Needs::Last(a), Needs::Last(b)) => Needs::Last(a.max(b)),
            (Needs::Found { wanted, .. }, Needs::HasNulls) | (Needs::HasNulls, Needs::Found { wanted, .. }) => Needs::Found { wanted, or_null: true },
            (Needs::Found { wanted: a, .. }, Needs::Found { wanted: b, .. }) if a == b => Needs::Found { wanted: a, or_null: true },
            _ => Needs::All,
        }
    }
}

impl ListFunction {
    pub fn needs(&self) -> Needs {
        // No list has more values than that.
        let most = |place: u64| place.min(i32::MAX as u64) as usize;
        let is_nan = |wanted: &ConstantItem| matches!(wanted, ConstantItem::Number(number) if self.of.is_float() && float_order(*number, self.of.stored()) > self.of.stored().infinity());
        match &self.kind {
            ListKind::Length => Needs::Count,
            ListKind::HasNulls => Needs::HasNulls,
            ListKind::Has(place) | ListKind::Get(place) if *place < 0 => Needs::Last(most(place.unsigned_abs())),
            ListKind::Has(place) | ListKind::Get(place) => Needs::First(most(*place as u64)),
            ListKind::Slice(1.., to @ 0..) => Needs::First(most(*to as u64)),
            // The CPU doesn't think that NaN is the same as itself.
            ListKind::Any(Comparison::Eq, wanted) if !is_nan(wanted) => Needs::Found { wanted: wanted.clone(), or_null: false },
            _ => Needs::All,
        }
    }

    pub fn ty(&self) -> Type {
        match self.kind {
            ListKind::HasNulls | ListKind::Has(_) | ListKind::Any(..) => Type::Boolean,
            ListKind::Length | ListKind::Position(_) | ListKind::FirstNull | ListKind::FirstPresent | ListKind::LongestRun => Type::Int64,
            ListKind::Get(_) | ListKind::Flat => self.of,
            ListKind::Fold(fold) => fold.ty(self.of),
            ListKind::Sorted(ListOrder { of_places: true, .. }) => Type::list(Type::Int64),
            ListKind::Slice(..) | ListKind::OfSortKey | ListKind::OfItems | ListKind::Sorted(_) | ListKind::Turned => Type::list(self.of),
            ListKind::SortKey { .. } | ListKind::Joined(_) | ListKind::SplitItems(_) => Type::Text,
        }
    }

    pub fn bounds(&self) -> Bounds {
        match self.kind {
            ListKind::Length | ListKind::Position(_) | ListKind::FirstNull | ListKind::FirstPresent | ListKind::LongestRun | ListKind::Fold(Fold::Count) => Bounds::new(0, i32::MAX as i64),
            _ => self.ty().limits(),
        }
    }

    /// Whether it writes new strings.
    pub fn makes_text(&self) -> bool {
        matches!(self.kind, ListKind::Slice(..) | ListKind::SortKey { .. } | ListKind::OfItems | ListKind::Joined(_) | ListKind::SplitItems(_) | ListKind::Sorted(_) | ListKind::Turned | ListKind::Flat)
    }

    /// Whether the result is a number with an [error](crate::error_at) next to it.
    pub fn can_fail(&self) -> bool {
        matches!(self.kind, ListKind::Fold(fold) if fold.can_fail(self.of))
    }

    /// The address of that error, or 0.
    pub fn error(&self, list: &[u8]) -> i64 {
        if let ListKind::Fold(fold) = self.kind { fold.apply(List::new(self.of, list)).err().unwrap_or(0) } else { 0 }
    }

    /// A simple version, for tests and constants. Only for functions whose result is a number.
    pub fn apply(&self, list: &[u8]) -> i64 {
        let list = List::new(self.of, list);
        match &self.kind {
            ListKind::Length => list.len() as i64,
            ListKind::HasNulls => list.has_nulls() as i64,
            ListKind::Has(place) => item_at(list, *place).is_some() as i64,
            ListKind::Get(place) => if let Some(Item::Number(number)) = item_at(list, *place) { number } else { 0 },
            ListKind::Any(op, item) => list.iter().flatten().any(|other| op.holds(order_of(item.item(), other, self.of), 0)) as i64,
            ListKind::Position(item) => list.iter().position(|other| other == Some(item.item())).map_or(0, |number| number as i64 + 1),
            ListKind::FirstNull => list.iter().position(|other| other.is_none()).map_or(0, |number| number as i64 + 1),
            ListKind::FirstPresent => list.iter().position(|other| other.is_some()).map_or(0, |number| number as i64 + 1),
            ListKind::LongestRun => sort::simple_longest_run(list),
            ListKind::Fold(fold) => fold.apply(list).unwrap_or(0),
            _ => unreachable!("the result is a string"),
        }
    }

    /// The same for the others.
    pub fn apply_text(&self, text: &[u8]) -> Vec<u8> {
        let list = List::new(self.of, text);
        match &self.kind {
            ListKind::Get(place) => if let Some(Item::Bytes(bytes)) = item_at(list, *place) { bytes.to_vec() } else { vec![] },
            ListKind::Slice(from, to) => slice(list, *from, *to),
            ListKind::SortKey { with_list } => {
                let mut key = vec![];
                order::write_simple(list, &mut key);
                if *with_list {
                    key.extend(text);
                    key.extend((text.len() as u32).to_le_bytes());
                }
                key
            }
            ListKind::OfItems => items::simple_list(self.of, text),
            ListKind::Fold(Fold::Extreme { largest }) => {
                let texts = list.iter().flatten().map(|item| if let Item::Bytes(bytes) = item { bytes } else { unreachable!("it's a list of texts") });
                if *largest { texts.max() } else { texts.min() }.unwrap_or(b"").to_vec()
            }
            ListKind::Sorted(order) => sort::simple(list, *order),
            ListKind::Turned => sort::simple_pick(list, (1..=list.len() as i64).rev()),
            ListKind::Flat => {
                let of = values_of(self.of).expect("its values are lists");
                let lists = list.iter().flatten().map(|item| if let Item::Bytes(bytes) = item { List::new(of, bytes) } else { unreachable!("they are lists") });
                list_of(of, &lists.flat_map(|list| list.iter()).collect::<Vec<_>>())
            }
            ListKind::Joined(joined) => joined.apply(list.iter().map(|item| item.map(|item| if let Item::Bytes(bytes) = item { bytes } else { unreachable!("it's a list of texts") }))),
            ListKind::SplitItems(split) => split.apply(text),
            ListKind::OfSortKey => {
                let (rest, len) = text.split_last_chunk::<4>().expect("there's a list in it");
                rest[rest.len() - u32::from_le_bytes(*len) as usize..].to_vec()
            }
            _ => unreachable!("the result is a number"),
        }
    }

    /// How much memory it needs for new strings, for lists with these lengths.
    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        let strings: usize = match &self.kind {
            ListKind::Slice(..) => lens.map(|len| len.max(START)).sum(),
            ListKind::SortKey { with_list } => lens.map(|len| order::longest(len, *with_list)).sum(),
            ListKind::OfItems => lens.map(|len| items::longest(self.of, len)).sum(),
            ListKind::Joined(joined) => lens.map(|len| joined.longest(len)).sum(),
            ListKind::SplitItems(split) => lens.map(|len| split.longest(len)).sum(),
            ListKind::Sorted(order) => lens.map(|len| sort::longest(self.of, len, *order)).sum(),
            ListKind::Turned => lens.map(|len| sort::longest_turned(self.of, len)).sum(),
            ListKind::Flat => lens.map(concat::longest).sum(),
            _ => return WorkSize::default(),
        };
        WorkSize { strings: strings + NEW_TEXT_SLACK, ..WorkSize::default() }
    }

    pub fn memory(&self) -> Vec<Range<usize>> {
        match &self.kind {
            ListKind::Any(_, ConstantItem::Bytes(bytes)) | ListKind::Position(ConstantItem::Bytes(bytes)) => vec![bytes.memory()],
            ListKind::Joined(Joined { separator, null, .. }) => null.iter().chain([separator]).map(ConstantText::memory).collect(),
            ListKind::SplitItems(SplitItems { separator, null }) => separator.iter().chain(null).map(ConstantText::memory).collect(),
            _ => vec![],
        }
    }

    /// See [`TextFunction::emit`](super::TextFunction::emit).
    pub fn emit(&self, f: &mut Builder, list: TextVars) -> Val<X> {
        match &self.kind {
            ListKind::Length => look::count(f, list.first),
            ListKind::HasNulls => f.lsr_x(list.first, 63),
            ListKind::Has(place) => {
                let place = f.constant(*place as u64);
                look::has(f, self.of, list, place)
            }
            ListKind::Get(place) => {
                let place = f.constant(*place as u64);
                look::number(f, self.of, list, place)
            }
            ListKind::Any(op, item) => find::any(f, self.of, list, *op, &find::Wanted::Constant(item)),
            ListKind::Position(item) => find::position(f, self.of, list, &find::Wanted::Constant(item)),
            ListKind::FirstNull => find::first(f, self.of, list, true),
            ListKind::FirstPresent => find::first(f, self.of, list, false),
            ListKind::LongestRun => sort::longest_run(f, self.of, list),
            ListKind::Fold(fold) => fold.emit(f, self.of, list)[0],
            _ => unreachable!("the result is a string"),
        }
    }

    /// The same if the result is a part of the list, or a number that has an error next to it.
    pub fn emit_text(&self, f: &mut Builder, list: TextVars) -> [Val<X>; 2] {
        match &self.kind {
            ListKind::Get(place) => {
                let place = f.constant(*place as u64);
                look::text(f, list, place)
            }
            ListKind::OfSortKey => order::emit_list(f, list),
            ListKind::Fold(Fold::Extreme { largest }) if self.of.is_text() => fold::extreme_text(f, self.of, list, *largest),
            ListKind::Fold(fold) => fold.emit(f, self.of, list),
            _ => unreachable!("it's a number, or a new string"),
        }
    }

    /// The same if it's a new string. It goes to `strings`, which moves on.
    pub fn emit_new(&self, f: &mut Builder, list: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        match &self.kind {
            ListKind::Slice(from, to) => {
                let ends = [*from, *to].map(|end| f.constant(end as u64));
                make::slice(f, self.of, list, ends, strings)
            }
            ListKind::SortKey { with_list } => order::emit(f, self.of, list, *with_list, strings),
            ListKind::OfItems => items::emit(f, self.of, list, strings),
            ListKind::Joined(joined) => joined.emit(f, list, strings),
            ListKind::SplitItems(split) => split.emit(f, list, strings),
            ListKind::Sorted(order) => sort::emit(f, self.of, list, *order, strings),
            ListKind::Turned => sort::emit_turned(f, self.of, list, strings),
            ListKind::Flat => concat::flat(f, values_of(self.of).expect("its values are lists"), list, strings),
            _ => unreachable!("it isn't a new string"),
        }
    }
}

/// A function of a list and other values of the same row, which come after it. Or one of values that become a list. See [`ListKind`] and
/// [`RowFunction`](super::RowFunction).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListRow {
    Has,
    Get,
    Slice,
    /// With the comparison of the value and those of the list.
    Any(Comparison),
    Position,
    /// `ARRAY[...]` with this many values, at most [`MOST_MADE`].
    Make(usize),
    /// What `array_agg` collects for a value, see [`items`].
    Item,
    /// The values of both lists.
    Concat,
    /// `generate_series`, from its first value, the step and how many values there are.
    Series,
    /// The values that both lists have. In both, they have to be sorted, without nulls and with each value only once.
    Common,
    /// How many these are.
    CountCommon,
    /// The list with another number of values. If it `fills`, its last value isn't one of them, but takes the place of those that are missing. Otherwise, these are null.
    Resize { fills: bool },
    OfVectors(OfVectors),
}

impl ListRow {
    /// How many of its values are texts, or lists.
    pub fn texts(self, of: Type) -> usize {
        match self {
            ListRow::Has | ListRow::Get | ListRow::Slice => 1,
            ListRow::Any(_) | ListRow::Position => 1 + of.is_text() as usize,
            ListRow::Make(count) => if of.is_text() { count } else { 0 },
            ListRow::Item => of.is_text() as usize,
            ListRow::Concat | ListRow::Common | ListRow::CountCommon | ListRow::OfVectors(_) => 2,
            ListRow::Resize { .. } => 1,
            ListRow::Series => 0,
        }
    }

    pub fn numbers(self, of: Type) -> usize {
        match self {
            ListRow::Has | ListRow::Get | ListRow::Resize { .. } => 1,
            ListRow::Slice => 2,
            ListRow::Any(_) | ListRow::Position => !of.is_text() as usize,
            ListRow::Make(count) => if of.is_text() { 0 } else { count },
            ListRow::Item => !of.is_text() as usize,
            ListRow::Concat | ListRow::Common | ListRow::CountCommon | ListRow::OfVectors(_) => 0,
            ListRow::Series => 3,
        }
    }

    pub fn ty(self, of: Type) -> Type {
        match self {
            ListRow::Has | ListRow::Any(_) => Type::Boolean,
            ListRow::Get | ListRow::OfVectors(_) => of,
            ListRow::Position | ListRow::CountCommon => Type::Int64,
            ListRow::Slice | ListRow::Make(_) | ListRow::Concat | ListRow::Series | ListRow::Common | ListRow::Resize { .. } => Type::list(of),
            ListRow::Item => Type::Text,
        }
    }

    /// The same as a function of only the list, if there are constants for all others.
    pub fn with_constants(self, of: Type, texts: &[Option<&[u8]>], numbers: &[i64]) -> Option<ListFunction> {
        let item = || Some(if of.is_text() { ConstantItem::Bytes(ConstantText::new(texts[0]?)) } else { ConstantItem::Number(numbers[0]) });
        let kind = match self {
            ListRow::Has => ListKind::Has(numbers[0]),
            ListRow::Get => ListKind::Get(numbers[0]),
            ListRow::Slice => ListKind::Slice(numbers[0], numbers[1]),
            ListRow::Any(op) => ListKind::Any(op, item()?),
            ListRow::Position => ListKind::Position(item()?),
            ListRow::Make(_) | ListRow::Item | ListRow::Concat | ListRow::Series | ListRow::Common | ListRow::CountCommon | ListRow::Resize { .. } | ListRow::OfVectors(_) => return None,
        };
        Some(ListFunction { of, kind })
    }

    /// The bytes of all texts of a row.
    fn bytes(self, of: Type, row: &[u64]) -> usize {
        (0..self.texts(of)).map(|text| Text { first: row[2 * text], rest: 0 }.len()).sum()
    }

    /// See [`RowFunction::work_size`](super::RowFunction::work_size).
    pub fn work_size(self, of: Type, values: &[u64], rows: usize) -> usize {
        let width = values.len() / rows.max(1);
        let texts = || values.chunks_exact(width.max(1)).map(|row| self.bytes(of, row)).sum::<usize>();
        match self {
            ListRow::Slice => texts() + rows * START + NEW_TEXT_SLACK,
            ListRow::Make(count) => texts() + rows * make::size_without_texts(of, count) + NEW_TEXT_SLACK,
            ListRow::Item if of.is_text() => texts() + rows * END_WIDTH + NEW_TEXT_SLACK,
            ListRow::Concat => values.chunks_exact(width.max(1)).map(|row| concat::longest(self.bytes(of, row))).sum::<usize>() + NEW_TEXT_SLACK,
            ListRow::Series => values.chunks_exact(width.max(1)).map(|row| series::size(row[2] as i64)).fold(NEW_TEXT_SLACK, usize::saturating_add),
            ListRow::Common => values.chunks_exact(width.max(1)).map(|row| sort::longest_turned(of, Text { first: row[0], rest: 0 }.len())).sum::<usize>() + NEW_TEXT_SLACK,
            ListRow::Resize { fills } => values.chunks_exact(width.max(1)).map(|row| sort::longest_resized(self.bytes(of, row), row[2] as i64, fills)).fold(NEW_TEXT_SLACK, usize::saturating_add),
            _ => 0,
        }
    }

    /// Whether the result of a row could be longer than a string can be.
    pub fn is_too_long(self, of: Type, row: &[u64]) -> bool {
        let bytes = self.bytes(of, row);
        let longest = match self {
            ListRow::Make(count) => bytes + make::size_without_texts(of, count),
            ListRow::Item => bytes + END_WIDTH,
            ListRow::Concat => concat::longest(bytes),
            ListRow::Series => series::size(row[2] as i64),
            ListRow::Resize { fills } => sort::longest_resized(bytes, row[2] as i64, fills),
            _ => return false,
        };
        u32::try_from(longest).is_err()
    }

    /// For those whose result is a number.
    pub fn emit(self, f: &mut Builder, of: Type, texts: &[TextVars], numbers: &[Var<X>]) -> Val<X> {
        let wanted = || if of.is_text() { find::Wanted::Text([texts[1].first, texts[1].rest]) } else { find::Wanted::Number(numbers[0]) };
        match self {
            ListRow::Has => look::has(f, of, texts[0], numbers[0].fixed()),
            ListRow::Get => look::number(f, of, texts[0], numbers[0].fixed()),
            ListRow::Position => find::position(f, of, texts[0], &wanted()),
            ListRow::Any(op) => find::any(f, of, texts[0], op, &wanted()),
            ListRow::CountCommon => two::count_common(f, of, [texts[0], texts[1]]),
            ListRow::OfVectors(function) => function.emit(f, of, [texts[0], texts[1]]),
            ListRow::Slice | ListRow::Make(_) | ListRow::Item | ListRow::Concat | ListRow::Series | ListRow::Common | ListRow::Resize { .. } => unreachable!("the result is a text"),
        }
    }

    /// For the others. New lists go to `strings`, which moves on.
    pub fn emit_text(self, f: &mut Builder, of: Type, texts: &[TextVars], numbers: &[Var<X>], strings: Var<P>) -> [Val<X>; 2] {
        match self {
            ListRow::Get => look::text(f, texts[0], numbers[0].fixed()),
            ListRow::Slice => make::slice(f, of, texts[0], [numbers[0].fixed(), numbers[1].fixed()], strings),
            ListRow::Concat => concat::concat(f, of, [texts[0], texts[1]], strings),
            ListRow::Series => series::emit(f, [numbers[0], numbers[1], numbers[2]], strings),
            ListRow::Common => two::write_common(f, of, [texts[0], texts[1]], strings),
            ListRow::Resize { fills } => sort::resize(f, of, texts[0], numbers[0].fixed(), fills, strings),
            _ => unreachable!("the result is a number, or it has a kernel of its own"),
        }
    }
}

/// A number from two lists. A simple version.
pub fn simple_two(function: ListRow, of: Type, lists: [&[u8]; 2]) -> i64 {
    let lists = lists.map(|list| List::new(of, list));
    match function {
        ListRow::CountCommon => two::simple_common(lists).len() as i64,
        ListRow::OfVectors(function) => function.apply(lists),
        _ => unreachable!("the result is a text, or it's about one list"),
    }
}

/// The values that both lists have. A simple version.
pub fn simple_common(of: Type, lists: [&[u8]; 2]) -> Vec<u8> {
    list_of(of, &two::simple_common(lists.map(|list| List::new(of, list))))
}

/// A list with another number of values. A simple version.
pub fn simple_resize(of: Type, list: &[u8], count: i64, fills: bool) -> Vec<u8> {
    sort::simple_resize(List::new(of, list), count, fills)
}

/// The values of both lists. A simple version.
pub fn simple_concat(of: Type, lists: [&[u8]; 2]) -> Vec<u8> {
    let items: Vec<Option<Item>> = lists.iter().flat_map(|list| List::new(of, list).iter()).collect();
    list_of(of, &items)
}

/// The number of the value at a place, counted from 0.
fn number_of(list: List, place: i64) -> Option<usize> {
    let number = if place > 0 { place - 1 } else { list.len() as i64 + place };
    usize::try_from(number).ok().filter(|number| place != 0 && *number < list.len())
}

fn item_at<'a>(list: List<'a>, place: i64) -> Option<Item<'a>> {
    list.get(number_of(list, place)?)
}

/// Less than 0 if the first one comes before the second one, 0 if they are the same, and otherwise more.
fn order_of(left: Item, right: Item, ty: Type) -> i64 {
    let order = |number: i64| if ty.is_float() { float_order(number, ty.stored()) } else { number };
    let order = match (left, right) {
        (Item::Number(left), Item::Number(right)) => order(left).cmp(&order(right)),
        (Item::Bytes(left), Item::Bytes(right)) => left.cmp(right),
        _ => unreachable!("both have the same type"),
    };
    order as i64
}

fn slice(list: List, from: i64, to: i64) -> Vec<u8> {
    let count = list.len() as i64;
    let start = if from < 0 { count + from } else { from - 1 }.max(0);
    let end = if to < 0 { count + to + 1 } else { to }.min(count);
    let items: Vec<Option<Item>> = (start..end).map(|number| list.get(number as usize)).collect();
    list_of(list.of, &items)
}

impl fmt::Debug for ConstantItem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ConstantItem::Number(number) => write!(f, "{number}"),
            ConstantItem::Bytes(bytes) => write!(f, "{bytes:?}"),
        }
    }
}

impl fmt::Debug for ListFunction {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let of = self.of;
        match &self.kind {
            ListKind::Length => write!(f, "ListLength"),
            ListKind::HasNulls => write!(f, "HasNulls({of})"),
            ListKind::Has(place) => write!(f, "HasItem({of}, {place})"),
            ListKind::Get(place) => write!(f, "GetItem({of}, {place})"),
            ListKind::Slice(from, to) => write!(f, "Slice({of}, {from}, {to})"),
            ListKind::Any(op, item) => write!(f, "Any({of}, {item:?} {op:?})"),
            ListKind::FirstNull => write!(f, "FirstNull({of})"),
            ListKind::FirstPresent => write!(f, "FirstPresent({of})"),
            ListKind::LongestRun => write!(f, "LongestRun({of})"),
            ListKind::Fold(fold) => write!(f, "{fold:?}({of})"),
            ListKind::Sorted(order) => write!(f, "{order:?}({of})"),
            ListKind::Turned => write!(f, "Turned({of})"),
            ListKind::Flat => write!(f, "Flat({of})"),
            ListKind::Position(item) => write!(f, "ItemPosition({of}, {item:?})"),
            ListKind::SortKey { with_list } => write!(f, "SortKey({of}, {with_list})"),
            ListKind::OfSortKey => write!(f, "OfSortKey({of})"),
            ListKind::OfItems => write!(f, "OfItems({of})"),
            ListKind::Joined(joined) => write!(f, "{joined:?}"),
            ListKind::SplitItems(split) => write!(f, "{split:?}"),
        }
    }
}
