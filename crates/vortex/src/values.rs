//! Values that were decoded, for as many rows as somebody has asked for.

use crate::{
    proto::Scalar,
    types::{DType, Kind, Shape, Step},
};
use extension::{Memory, broken, fail, require};
use std::{cell::Cell, ops::Range, sync::Arc};

/// Counts memory for as long as it exists. That's for everything whose size only depends on what a file says, and has to come before the memory itself.
pub struct Room<'a> {
    memory: &'a dyn Memory,
    bytes: Cell<usize>,
}

impl<'a> Room<'a> {
    pub fn new(memory: &'a dyn Memory) -> Self {
        Room { memory, bytes: Cell::new(0) }
    }

    /// For so many values with a number of bytes each.
    pub fn take(&self, count: usize, size: usize) {
        let bytes = count.checked_mul(size).unwrap_or_else(|| broken("a size in it is far too large"));
        self.memory.take(bytes).unwrap_or_else(|error| fail(error));
        self.bytes.set(self.bytes.get() + bytes);
    }

    /// How much it has counted. Whoever calls this gives that back later.
    pub fn keep(self) -> usize {
        self.bytes.take()
    }

    /// Another one that counts in the same place.
    pub fn another(&self) -> Self {
        Room::new(self.memory)
    }
}

impl Drop for Room<'_> {
    fn drop(&mut self) {
        self.memory.give_back(self.bytes.get());
    }
}

#[derive(Clone)]
pub struct Values<'a> {
    pub content: Content<'a>,
    /// Whether each value isn't null, unless none of them is. There can be anything in place of nulls.
    pub valid: Option<Vec<bool>>,
}

#[derive(Clone)]
pub enum Content<'a> {
    /// Booleans as 0 and 1, whole numbers, the bits of floats, and decimals without their point.
    Numbers(Vec<i128>),
    Texts(Vec<Text<'a>>),
    /// Where the values of each list are among all of these.
    Lists(Vec<Range<usize>>, Arc<Elements<'a>>),
}

pub struct Elements<'a> {
    pub values: Values<'a>,
    /// There can be any number of them.
    pub room: Option<Room<'a>>,
}

#[derive(Clone)]
pub enum Text<'a> {
    /// Right in the file.
    InFile(&'a [u8]),
    /// A part of what was decoded.
    Decoded(Arc<Decoded<'a>>, Range<usize>),
}

/// Bytes that weren't in the file like this.
pub struct Decoded<'a> {
    pub bytes: Vec<u8>,
    room: Room<'a>,
}

impl<'a> Decoded<'a> {
    pub fn new(room: Room<'a>) -> Self {
        Decoded { bytes: vec![], room }
    }

    /// Adds some, and counts them before there's memory for them.
    pub fn push(&mut self, bytes: &[u8]) {
        let len = self.bytes.len() + bytes.len();
        if len > self.bytes.capacity() {
            let capacity = len.max(2 * self.bytes.capacity()).max(256);
            self.room.take(capacity - self.bytes.capacity(), 1);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend(bytes);
    }
}

impl Text<'_> {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Text::InFile(bytes) => bytes,
            Text::Decoded(all, range) => &all.bytes[range.clone()],
        }
    }
}

impl<'a> Text<'a> {
    /// What has to stay in memory for it.
    pub fn decoded(&self) -> Option<Arc<Decoded<'a>>> {
        if let Text::Decoded(all, _) = self { Some(all.clone()) } else { None }
    }
}

impl<'a> Values<'a> {
    pub fn numbers(numbers: Vec<i128>) -> Self {
        Values { content: Content::Numbers(numbers), valid: None }
    }

    /// As many nulls, for whatever is at the end of a path.
    pub fn nulls(count: usize, ty: &DType, path: &[Step]) -> Self {
        let content = match ty.stored().shape(path) {
            Shape::There => Content::Numbers(vec![0; count]),
            Shape::Single(ty) => match ty.stored().kind {
                Kind::Text | Kind::Binary => Content::Texts(vec![Text::InFile(&[]); count]),
                Kind::Other(_) => broken("it has values of a type that can't be read yet"),
                // Such as UUIDs, which are lists of bytes.
                Kind::FixedList(..) => return Values::nulls(count, ty.stored(), &[]),
                _ => Content::Numbers(vec![0; count]),
            },
            Shape::List(of, path) => Content::Lists(vec![0..0; count], Arc::new(Elements { values: Values::nulls(0, of, path), room: None })),
        };
        Values { content, valid: Some(vec![false; count]) }
    }

    /// A single value of a file, or a part of it.
    pub fn single(scalar: &Scalar<'a>, ty: &DType, path: &[Step]) -> Self {
        let ty = ty.stored();
        match (scalar, &ty.kind, path) {
            (Scalar::Null, ..) => Values::nulls(1, ty, path),
            (Scalar::Several(_), Kind::Struct(_), [Step::There, ..]) => Values::numbers(vec![1]),
            (Scalar::Several(values), Kind::Struct(fields), [Step::Field(number), path @ ..]) => Values::single(&values[*number], &fields[*number].1, path),
            (Scalar::Several(values), Kind::List(of) | Kind::FixedList(of, _) | Kind::Map(of), _) => {
                if let Kind::FixedList(_, len) = &ty.kind {
                    require(values.len() == *len, "a single value in it is a list with another length");
                }
                let elements = Values::all(values.iter().map(|value| Values::single(value, of, path)).collect(), of, path);
                Values { content: Content::Lists(vec![0..values.len()], Arc::new(Elements { values: elements, room: None })), valid: None }
            }
            (Scalar::Number(number), ..) => Values::numbers(vec![*number]),
            (Scalar::Text(bytes), ..) => Values { content: Content::Texts(vec![Text::InFile(bytes)]), valid: None },
            _ => broken("a single value in it has another type than its column"),
        }
    }

    pub fn len(&self) -> usize {
        match &self.content {
            Content::Numbers(numbers) => numbers.len(),
            Content::Texts(texts) => texts.len(),
            Content::Lists(lists, _) => lists.len(),
        }
    }

    pub fn is_valid(&self, number: usize) -> bool {
        self.valid.as_ref().is_none_or(|valid| valid[number])
    }

    pub fn as_numbers(&self) -> &[i128] {
        if let Content::Numbers(numbers) = &self.content { numbers } else { broken("it has something else where there should be numbers") }
    }

    /// The same as places, such as those in a dictionary. Whoever uses them checks that they aren't too large.
    pub fn as_places(&self) -> Vec<Option<usize>> {
        self.as_numbers().iter().enumerate().map(|(i, number)| self.is_valid(i).then(|| usize::try_from(*number).unwrap_or(usize::MAX))).collect()
    }

    /// The same if they were calculated from these.
    pub fn with_numbers(self, change: impl Fn(i128) -> i128) -> Self {
        // For nulls, there's nothing to calculate, and it could fail.
        let numbers = (0..self.len()).map(|i| if self.is_valid(i) { change(self.as_numbers()[i]) } else { 0 }).collect();
        Values { content: Content::Numbers(numbers), valid: self.valid }
    }

    /// Those with these numbers, in this order. `None` is null.
    pub fn pick(&self, numbers: &[Option<usize>]) -> Self {
        let valid: Vec<bool> = numbers.iter().map(|number| number.is_some_and(|number| self.is_valid(number))).collect();
        fn of<T: Clone>(values: &[T], numbers: &[Option<usize>], null: T) -> Vec<T> {
            numbers.iter().map(|number| number.map_or(null.clone(), |number| values[number].clone())).collect()
        }
        let content = match &self.content {
            Content::Numbers(values) => Content::Numbers(of(values, numbers, 0)),
            Content::Texts(values) => Content::Texts(of(values, numbers, Text::InFile(&[]))),
            Content::Lists(values, elements) => Content::Lists(of(values, numbers, 0..0), elements.clone()),
        };
        Values { content, valid: valid.contains(&false).then_some(valid) }
    }

    /// Several ones after each other. They all have the same type, which is only needed if there are none.
    pub fn all(mut parts: Vec<Values<'a>>, ty: &DType, path: &[Step]) -> Self {
        if parts.len() == 1 {
            return parts.remove(0);
        }
        let Some(first) = parts.first() else { return Values::nulls(0, ty, path) };
        let valid = parts.iter().any(|part| part.valid.is_some()).then(|| parts.iter().flat_map(|part| (0..part.len()).map(|i| part.is_valid(i))).collect());
        const DIFFERENT: &str = "two pieces of a column in it have different types";
        let content = match &first.content {
            Content::Numbers(_) => Content::Numbers(parts.iter().flat_map(|part| part.as_numbers().iter().copied()).collect()),
            Content::Texts(_) => Content::Texts(parts.into_iter().flat_map(|part| if let Content::Texts(texts) = part.content { texts } else { broken(DIFFERENT) }).collect()),
            Content::Lists(..) => {
                let (mut lists, mut elements, mut rooms, mut before) = (vec![], vec![], None::<Room>, 0);
                for part in parts {
                    let Content::Lists(of_part, inner) = part.content else { broken(DIFFERENT) };
                    lists.extend(of_part.into_iter().map(|list| list.start + before..list.end + before));
                    let count = inner.values.len();
                    if let Some(room) = &inner.room {
                        // They are copied, so that needs memory once more.
                        rooms.get_or_insert_with(|| room.another()).take(count, ELEMENT);
                    }
                    before += count;
                    elements.push(inner.values.clone());
                }
                let Shape::List(of, path) = ty.stored().shape(path) else { broken(DIFFERENT) };
                Content::Lists(lists, Arc::new(Elements { values: Values::all(elements, of, path), room: rooms }))
            }
        };
        Values { content, valid }
    }

    /// Null where this says so as well.
    pub fn and_valid(mut self, valid: Option<Vec<bool>>) -> Self {
        self.valid = match (self.valid, valid) {
            (Some(own), Some(valid)) => Some(own.into_iter().zip(valid).map(|(own, valid)| own && valid).collect()),
            (own, valid) => own.or(valid),
        };
        self
    }
}

/// About how many bytes a value takes here, with everything around it.
pub const ELEMENT: usize = 64;
