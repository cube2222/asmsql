//! Lists with anything in them, as a writer could store them. They have to be the same as if each one was written on its own.

use crate::{
    array::{Array, Encoding},
    list_columns::{ListColumn, ListSpace},
    random_chains::{Unlimited, Writer, values},
    random_texts::bytes_of,
    text_columns::{Given, Rows, WantedTexts},
    types::{DType, Kind, Number},
    values::Room,
};
use extension::{BATCH, Bounds, Bytes, ListPart, Type, reading};

/// What's in a list. Floats are bits.
#[derive(Clone, Debug)]
enum Value {
    Number(i64),
    Text(Vec<u8>),
    List(Vec<Option<Value>>),
}

/// The bytes of a list, see [`Type::List`].
fn written(list: &[Option<Value>], of: Type) -> Vec<u8> {
    let has_nulls = list.iter().any(|value| value.is_none());
    let mut bytes = (list.len() as u32 | (has_nulls as u32) << 31).to_le_bytes().to_vec();
    let width = if of.stored().width() == 8 { 8 } else { 4 };
    let mut parts = vec![];
    let start = 4 + width * list.len() + if has_nulls { list.len().div_ceil(8) } else { 0 };
    for value in list {
        match value {
            None if of.is_text() => {}
            None => bytes.extend(vec![0; width]),
            Some(Value::Number(number)) => {
                // There's only one zero and one `NaN` in lists.
                let number = match of {
                    Type::Float32 if f32::from_bits(*number as u32).is_nan() => 0x7f80_0001,
                    Type::Float64 if f64::from_bits(*number as u64).is_nan() => 0x7ff0_0000_0000_0001,
                    Type::Float32 if f32::from_bits(*number as u32) == 0.0 => 0,
                    Type::Float64 if f64::from_bits(*number as u64) == 0.0 => 0,
                    _ => *number,
                };
                bytes.extend(&number.to_le_bytes()[..width]);
            }
            Some(Value::Text(text)) => parts.extend(text),
            Some(Value::List(list)) => parts.extend(written(list, if let Type::List(of) = of { *of } else { unreachable!("these are lists") })),
        }
        if of.is_text() {
            bytes.extend(((start + parts.len()) as u32).to_le_bytes());
        }
    }
    if has_nulls {
        bytes.extend(list.chunks(8).map(|values| values.iter().rev().fold(0, |bits, value| bits << 1 | value.is_some() as u8)));
    }
    [bytes, parts].concat()
}

impl<'a> Writer<'a> {
    fn anything(&mut self, count: usize, depth: usize) -> (Array<'a>, Type, Vec<Option<Value>>) {
        let chain = self.below(3);
        let (array, of, all) = match self.below(if depth > 0 { 6 } else { 4 }) {
            0 | 1 => {
                let (number, of) = [(Number::I32, Type::Int32), (Number::I64, Type::Int64)][self.below(2)];
                let all = values(self, count, Bounds::new(of.stored().min() / 2, of.stored().max() / 2));
                (self.numbers(number, &all, chain), of, all.into_iter().map(|number| Value::Number(number as i64)).collect::<Vec<_>>())
            }
            2 => {
                let (number, of) = [(Number::F32, Type::Float32), (Number::F64, Type::Float64)][self.below(2)];
                let (array, all) = self.floats(number, count, chain);
                (array, of, all.into_iter().map(|bits| Value::Number(bits as i64)).collect())
            }
            3 => {
                let with_nulls = self.one_in(2);
                let all = self.some_texts(count, with_nulls);
                return (self.texts(&all, chain), Type::Text, all.into_iter().map(|text| text.map(Value::Text)).collect());
            }
            _ => {
                let (array, of, all) = self.lists(count, depth - 1);
                return (array, Type::list(of), all.into_iter().map(|list| list.map(Value::List)).collect());
            }
        };
        let (valid, is_valid) = self.valid(count);
        let ty = array.ty.clone();
        let array = Array::new(count, ty, Encoding::Masked { values: Box::new(array), valid });
        (array, of, all.into_iter().zip(is_valid).map(|(value, is_valid)| is_valid.then_some(value)).collect())
    }

    /// So many lists, and the type of what's in them.
    fn lists(&mut self, count: usize, depth: usize) -> (Array<'a>, Type, Vec<Option<Vec<Option<Value>>>>) {
        let longest = [1, 4, 4, 30, 800, 9000][self.below(6)];
        // All of them together shouldn't have too many.
        let longest = longest.min(1 + 40_000 / count.max(1));
        let (valid, is_valid) = self.valid(count);
        let kind = self.below(3);
        let fixed = self.below(longest + 1);
        let lens: Vec<usize> = (0..count).map(|_| if kind == 0 { fixed } else { self.below(longest + 1) }).collect();
        let mut starts: Vec<usize> = lens.iter().scan(0, |at, len| Some(std::mem::replace(at, *at + len))).collect();
        let all: usize = lens.iter().sum();
        starts.push(all);
        let (elements, of, values) = self.anything(all, depth);
        let of_lists = if kind == 0 { Kind::FixedList(elements.ty.clone().into(), fixed) } else { Kind::List(elements.ty.clone().into()) };
        let elements = Box::new(elements);
        let encoding = match kind {
            0 => {
                self.names.push("fixed length");
                Encoding::FixedLists { len: fixed, elements, valid }
            }
            1 => {
                self.names.push("one after the other");
                Encoding::Lists { starts: starts.clone(), elements, valid }
            }
            _ => {
                self.names.push("any order");
                // Some have the values of another one, and nulls can refer to anything.
                for row in 0..count {
                    match self.below(4) {
                        0 => starts[row] = self.below(all - lens[row] + 1),
                        1 if !is_valid[row] => starts[row] = all + 1 + self.below(1000),
                        _ => {}
                    }
                }
                let [starts, lengths] = [self.sizes(starts[..count].iter().copied()), self.sizes(lens.iter().copied())];
                Encoding::ListViews { starts, lengths, elements, valid }
            }
        };
        let lists = (0..count).map(|row| is_valid[row].then(|| values[starts[row]..starts[row] + lens[row]].to_vec())).collect();
        (Array::new(count, DType::new(of_lists), encoding), of, lists)
    }
}

fn check(seed: u64) -> Vec<&'static str> {
    let make = |segment| {
        let mut writer = Writer::new(seed, segment);
        let count = [1 + writer.below(20), 1 + writer.below(5000)][writer.below(2)];
        let (array, of, lists) = writer.lists(count, 2);
        (writer, array, of, lists)
    };
    let mut segment = make(&[]).0.bytes;
    segment.resize(segment.len() + extension::TEXT_SLACK, 0);
    let (mut writer, array, of, lists) = make(&segment);
    let (len, room) = (array.len, Room::new(&Unlimited));
    let (Kind::List(of_file) | Kind::FixedList(of_file, _)) = &array.ty.kind else { unreachable!("these are lists") };
    let given = Given { segment: &segment, room: &room, wanted: WantedTexts { can_match: &|_| true, lengths: None, patterns: 0 }, lasts: false };
    let Some(column) = ListColumn::of(&array, (of_file, &[]), of, given) else {
        writer.names.push("no fast way");
        return writer.names;
    };
    writer.names.push(if matches!(of, Type::List(_)) { "lists" } else if of.is_text() { "texts" } else { "numbers" });
    let mut space = ListSpace::default();
    for _ in 0..4 {
        // Two parts of a batch from anywhere, all of their rows or only some.
        space.clear();
        let most = 1 + writer.below(4);
        let (name, part) = [("all", ListPart::All), ("count", ListPart::Count), ("first", ListPart::First(most)), ("last", ListPart::Last(most))][writer.below(4)];
        writer.names.push(name);
        let mut expected = vec![];
        for _ in 0..2 {
            let start = [0, writer.below(len + 1)][writer.below(2)];
            let all = start..start + [BATCH / 2, writer.below(BATCH / 2)][writer.below(2)].min(len - start);
            let one_in = [0, 2, 50][writer.below(3)];
            let some: Option<Vec<u32>> = (one_in > 0).then(|| (0..all.len() as u32).filter(|_| writer.one_in(one_in)).collect());
            column.write(&segment, &Rows { all: all.clone(), some: some.as_deref() }, part, &mut space, &room);
            expected.extend(some.unwrap_or_else(|| (0..all.len() as u32).collect()).into_iter().map(|row| all.start + row as usize));
        }
        assert_eq!(space.lists.len(), expected.len());
        for (found, row) in space.lists.iter().zip(expected) {
            assert_eq!(column.valid.is_set(&segment, row), lists[row].is_some(), "seed {seed}, row {row}, {:?}", writer.names);
            let Some(list) = &lists[row] else { continue };
            let list = match part {
                ListPart::All => &list[..],
                ListPart::First(most) => &list[..most.min(list.len())],
                ListPart::Last(most) => &list[list.len().saturating_sub(most)..],
                ListPart::Count => {
                    assert_eq!(*found, Bytes { first: (list.len() as u64) << 32 | 4, rest: 0 }, "seed {seed}, row {row}, {:?}", writer.names);
                    continue;
                }
            };
            let bytes = written(list, of);
            assert_eq!(bytes_of(found), bytes, "seed {seed}, row {row}: {list:?}, {:?}", writer.names);
            assert_eq!(*found, Bytes { rest: if found.has_address() { found.rest } else { Bytes::new(&bytes).rest }, ..Bytes::new(&bytes) }, "seed {seed}, row {row}: there are zeros after a short list");
        }
    }
    if of.is_float() {
        check_vectors(seed, &mut writer, (&column, &lists, of), &segment, &room);
    }
    writer.names
}

/// Only the numbers of each list, without one around them. If some are null, it only has to say so.
fn check_vectors(seed: u64, writer: &mut Writer, (column, lists, of): (&ListColumn, &[Option<Vec<Option<Value>>>], Type), segment: &[u8], room: &Room) {
    writer.names.push("vectors");
    let (mut space, width) = (ListSpace::default(), of.stored().width());
    for _ in 0..3 {
        space.clear();
        let mut expected = vec![];
        // From two pieces in the same batch.
        for _ in 0..2 {
            let start = writer.below(lists.len());
            let all = start..lists.len().min(start + 1 + writer.below(BATCH / 2));
            let some: Option<Vec<u32>> = writer.one_in(2).then(|| (0..all.len() as u32).filter(|_| writer.one_in(3)).collect());
            column.write_vectors(segment, &Rows { all: all.clone(), some: some.as_deref() }, &mut space, room);
            expected.extend(some.unwrap_or_else(|| (0..all.len() as u32).collect()).into_iter().map(|row| all.start + row as usize));
        }
        space.place_vectors();
        assert_eq!(space.lists.len(), expected.len());
        for (found, row) in space.lists.iter().zip(expected) {
            let Some(list) = &lists[row] else { continue };
            let numbers: Option<Vec<u8>> = list.iter().map(|value| if let Some(Value::Number(number)) = value { Some(number.to_le_bytes()[..width].to_vec()) } else { None }).collect::<Option<Vec<_>>>().map(|numbers| numbers.concat());
            let found = bytes_of(found);
            match numbers {
                Some(numbers) => assert_eq!(found, numbers, "seed {seed}, row {row}: {list:?}, {:?}", writer.names),
                None => {
                    writer.names.push("vectors with nulls");
                    assert_eq!(found.len(), list.len() * width + 1, "seed {seed}, row {row}: {list:?}, {:?}", writer.names);
                }
            }
        }
    }
}

#[test]
fn lists_with_random_encodings() {
    let check = |seed| reading(|| format!("seed {seed}"), || Ok(check(seed))).unwrap_or_else(|error| panic!("{error}"));
    let mut names: Vec<_> = random::seeds("LIST_SEED", "LISTS", 300).flat_map(check).collect();
    println!("{} have no fast way", names.iter().filter(|name| **name == "no fast way").count());
    names.sort_unstable();
    names.dedup();
    names.retain(|name| ["all", "any order", "count", "first", "fixed length", "last", "lists", "numbers", "one after the other", "texts", "vectors", "vectors with nulls"].contains(name));
    assert_eq!(names.len(), 12, "{names:?}");
}
