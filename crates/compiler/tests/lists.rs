//! Compares the kernels for functions of lists with simple versions, and checks the order of lists.

mod kernels;

use backend::{Kernel, Pool};
use compiler::{
    Comparison, ConstantText, DAY, ListFunction, RowFunction, TextFunction, Type, Zone, float_order,
    Text,
    lists::{ConstantItem, Item, count_of, Joined, List, ListKind, ListRow, RANGES_SLACK, RangesFn, RangesKind, RangesState, SameFn, SplitItems, item, list_of, ranges, ranges_size, same, same_float, write_list},
    unnest::{MonthStep, SeriesFn, SeriesState, UNNEST_SLACK, UnnestFn, UnnestState, months, series, unnest},
};
use kernels::{Random, Row, Views, applied, check, check_rows, range, text};
use std::cmp::Ordering;

const COMPARISONS: [Comparison; 6] = [Comparison::Eq, Comparison::Ne, Comparison::Lt, Comparison::Le, Comparison::Gt, Comparison::Ge];

/// A value of a list, as an [`Item`] with its own memory.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Number(i64),
    Bytes(Vec<u8>),
}

impl Value {
    fn new(item: Item) -> Value {
        match item {
            Item::Number(number) => Value::Number(number),
            Item::Bytes(bytes) => Value::Bytes(bytes.to_vec()),
        }
    }

    fn item(&self) -> Item<'_> {
        match self {
            Value::Number(number) => Item::Number(*number),
            Value::Bytes(bytes) => Item::Bytes(bytes),
        }
    }
}

fn types() -> Vec<Type> {
    let decimal = |digits| Type::Decimal { digits, scale: 2 };
    let of = [Type::Boolean, Type::Int32, Type::Int64, Type::Date, Type::Timestamp, decimal(9), decimal(18), Type::Float32, Type::Float64, Type::Text];
    let nested = [Type::Int32, Type::Int64, Type::Float64, Type::Text].map(Type::list);
    [&of[..], &nested, &[Type::list(Type::list(Type::Int32)), Type::list(Type::list(Type::Text))]].concat()
}

/// Mostly one of a few, so that many are the same.
fn value(ty: Type, random: &mut Random) -> Value {
    if let Type::List(of) = ty {
        let most = [2, 4, 9][random.below(3)];
        return Value::Bytes(list(*of, most, random));
    }
    let float = [0.0, -0.0, 1.5, -1.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN, 1e30, 2.0][random.below(10)];
    match ty {
        Type::Text => {
            let texts = ["", "a", "ab", "abc", "\0", "\0\0", "a\0", "a\u{1}", "a\u{2}", "\u{1}\u{1}", "exactly 12 b", "exactly 16 bytes", "exactly 16 byteS", "a longer text with more than 16 bytes", "a longer text\0with more than 16 bytes"];
            let mut text = texts[random.below(texts.len())].as_bytes().to_vec();
            if random.below(6) == 0 {
                text.extend((0..random.below(80)).map(|_| random.next() as u8 % 4));
            }
            Value::Bytes(text)
        }
        Type::Boolean => Value::Number(random.below(2) as i64),
        // As a list has it.
        Type::Float32 => Value::Number(same_float((float as f32).to_bits() as i32 as i64, ty)),
        Type::Float64 => Value::Number(same_float(float.to_bits() as i64, ty)),
        _ => {
            let limits = [ty.limits().min, ty.limits().max, -1, 0, 1];
            Value::Number(if random.below(3) == 0 { limits[random.below(5)] } else { random.below(6) as i64 - 2 })
        }
    }
}

fn values(of: Type, most: usize, random: &mut Random) -> Vec<Option<Value>> {
    let nulls = [0, 0, 1, 5, 10][random.below(5)];
    (0..random.below(most)).map(|_| (random.below(10) >= nulls).then(|| value(of, random))).collect()
}

fn list(of: Type, most: usize, random: &mut Random) -> Vec<u8> {
    let values = values(of, most, random);
    list_of(of, &values.iter().map(|value| value.as_ref().map(Value::item)).collect::<Vec<_>>())
}

fn constant(value: &Value) -> ConstantItem {
    ConstantItem::new(value.item())
}

/// Lists with all kinds of lengths, and what takes the place of null.
fn lists(of: Type, count: usize, random: &mut Random) -> Vec<Vec<u8>> {
    let mut lists: Vec<Vec<u8>> = (0..count).map(|_| {
        let most = [1, 4, 10, 40, 100][random.below(5)];
        list(of, most, random)
    }).collect();
    lists.push(vec![]);
    lists
}

fn place(random: &mut Random) -> i64 {
    match random.below(8) {
        0 => [i64::MIN, i64::MAX, 0, 1 << 40, -(1 << 40)][random.below(5)],
        1 => random.below(120) as i64 - 60,
        _ => random.below(12) as i64 - 5,
    }
}

#[test]
fn what_is_written_is_read_again() {
    let mut random = Random(1);
    for of in types() {
        for _ in 0..200 {
            let values = values(of, 30, &mut random);
            let items: Vec<Option<Item>> = values.iter().map(|value| value.as_ref().map(Value::item)).collect();
            let list = list_of(of, &items);
            assert_eq!(List::new(of, &list).iter().collect::<Vec<_>>(), items, "{of}[]");
        }
    }
    // The examples at the start of the file.
    assert_eq!(list_of(Type::Int32, &[Some(Item::Number(7)), None]), [2, 0, 0, 0x80, 7, 0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(list_of(Type::Text, &[Some(Item::Bytes(b"ab")), Some(Item::Bytes(b"c"))]), [2, 0, 0, 0, 14, 0, 0, 0, 15, 0, 0, 0, b'a', b'b', b'c']);
    assert_eq!(list_of(Type::Int32, &[]), [0; 4]);
}

#[test]
fn functions_with_constants() {
    let rounds = std::env::var("LIST_ROUNDS").map_or(12, |rounds| rounds.parse().unwrap());
    let mut random = Random(2);
    for round in 0..rounds {
        for of in types() {
            let lists = lists(of, 30, &mut random);
            let views = Views::new(&lists, &mut random);
            let mut kinds = vec![ListKind::Length, ListKind::HasNulls, ListKind::FirstNull, ListKind::SortKey { with_list: false }, ListKind::SortKey { with_list: true }];
            for _ in 0..4 {
                let (from, to) = (place(&mut random), place(&mut random));
                kinds.extend([ListKind::Has(from), ListKind::Get(from), ListKind::Slice(from, to)]);
                let wanted = value(of, &mut random);
                kinds.push(ListKind::Position(constant(&wanted)));
                let op = COMPARISONS[if matches!(of, Type::List(_)) { random.below(2) } else { random.below(6) }];
                kinds.push(ListKind::Any(op, constant(&wanted)));
            }
            for kind in kinds {
                check(&TextFunction::List(ListFunction { of, kind }), &lists, &views, round % 2 == 0, |_| true);
            }
            let keys: Vec<Vec<u8>> = lists.iter().map(|list| ListFunction { of, kind: ListKind::SortKey { with_list: true } }.apply_text(list)).collect();
            let back = ListFunction { of, kind: ListKind::OfSortKey };
            assert!(keys.iter().zip(&lists).all(|(key, list)| back.apply_text(key) == *list));
            check(&TextFunction::List(back), &keys, &Views::new(&keys, &mut random), true, |_| true);
        }
    }
}

#[test]
fn functions_of_several_columns() {
    let rounds = std::env::var("LIST_ROUNDS").map_or(12, |rounds| rounds.parse().unwrap());
    let mut random = Random(3);
    for round in 0..rounds {
        for of in types() {
            let op = COMPARISONS[if matches!(of, Type::List(_)) { round % 2 } else { round % 6 }];
            for kind in [ListRow::Has, ListRow::Get, ListRow::Slice, ListRow::Position, ListRow::Any(op)] {
                let function = RowFunction::List { of, kind };
                let rows: Vec<Row> = lists(of, 30, &mut random).into_iter().map(|list| {
                    let (mut texts, mut numbers) = (vec![list], vec![]);
                    match kind {
                        ListRow::Position | ListRow::Any(_) => match value(of, &mut random) {
                            Value::Bytes(bytes) => texts.push(bytes),
                            Value::Number(number) => numbers.push(number),
                        },
                        _ => numbers.extend((0..function.numbers()).map(|_| place(&mut random))),
                    }
                    Row { texts, numbers, present: vec![] }
                }).collect();
                check_rows(function, &rows, round % 2 == 0, &mut random, &|row| Some(applied(function, row)));
            }
        }
    }
}

#[test]
fn new_lists() {
    let mut random = Random(4);
    for round in 0..200 {
        for of in types() {
            let count = [1, 2, 3, 4, 8, 9, 64, 65, 200][if round < 40 { random.below(9) } else { random.below(6) }];
            let nulls = [0, 1, 5, 10][random.below(4)];
            let rows: Vec<Row> = (0..random.below(20)).map(|_| {
                let (mut texts, mut numbers) = (vec![], vec![]);
                for _ in 0..count {
                    match value(of, &mut random) {
                        Value::Bytes(bytes) => texts.push(bytes),
                        Value::Number(number) => numbers.push(number),
                    }
                }
                Row { texts, numbers, present: (0..count).map(|_| random.below(10) >= nulls).collect() }
            }).collect();
            let expected = |row: &Row| {
                let items = row.texts.iter().map(|text| Item::Bytes(text)).chain(row.numbers.iter().map(|number| Item::Number(*number)));
                Some(list_of(of, &items.zip(&row.present).map(|(item, is_there)| is_there.then_some(item)).collect::<Vec<_>>()))
            };
            check_rows(RowFunction::List { of, kind: ListRow::Make(count) }, &rows, round % 10 == 0, &mut random, &expected);
        }
    }
}

/// `array_agg` makes an item of each value, and a list of all of them in the end.
#[test]
fn lists_of_collected_values() {
    let mut random = Random(6);
    for round in 0..100 {
        for of in types() {
            let nulls = [0, 1, 5, 10][random.below(4)];
            let rows: Vec<Row> = (0..random.below(20)).map(|_| {
                let (texts, numbers) = match value(of, &mut random) {
                    Value::Bytes(bytes) => (vec![bytes], vec![]),
                    Value::Number(number) => (vec![], vec![number]),
                };
                Row { texts, numbers, present: vec![random.below(10) >= nulls] }
            }).collect();
            let expected = |row: &Row| {
                let value = row.texts.first().map_or_else(|| Item::Number(row.numbers[0]), |text| Item::Bytes(text));
                Some(item(of, row.present[0].then_some(value)))
            };
            check_rows(RowFunction::List { of, kind: ListRow::Item }, &rows, round % 10 == 0, &mut random, &expected);

            let all: Vec<Vec<Option<Value>>> = (0..20).map(|_| {
                let most = [1, 3, 10, 70][random.below(4)];
                values(of, most, &mut random)
            }).collect();
            let items: Vec<Vec<u8>> = all.iter().map(|values| values.iter().flat_map(|value| item(of, value.as_ref().map(Value::item))).collect()).collect();
            let function = ListFunction { of, kind: ListKind::OfItems };
            for (values, items) in all.iter().zip(&items) {
                assert_eq!(function.apply_text(items), list_of(of, &values.iter().map(|value| value.as_ref().map(Value::item)).collect::<Vec<_>>()));
            }
            check(&TextFunction::List(function), &items, &Views::new(&items, &mut random), round % 10 == 0, |_| true);
        }
    }
}

/// Both can have nulls or not, and a null list is an empty one.
#[test]
fn two_lists_together() {
    let mut random = Random(8);
    for round in 0..100 {
        for of in types() {
            let most = [1, 2, 9, 70][random.below(4)];
            let rows: Vec<Row> = (0..random.below(30)).map(|_| Row { texts: vec![list(of, most, &mut random), list(of, most, &mut random)], numbers: vec![], present: vec![random.below(5) > 0, random.below(5) > 0] }).collect();
            let expected = |row: &Row| {
                let sides = [0, 1].map(|side| if row.present[side] { &row.texts[side][..] } else { &[] });
                let items: Vec<Option<Item>> = sides.iter().flat_map(|list| List::new(of, list).iter()).collect();
                row.present.contains(&true).then(|| list_of(of, &items))
            };
            check_rows(RowFunction::List { of, kind: ListRow::Concat }, &rows, round % 10 == 0, &mut random, &expected);
        }
    }
}

fn constant_text(text: &str) -> ConstantText {
    ConstantText::new(text.as_bytes())
}

/// The texts of a list as one, a text as the values of a list, and the quotes that texts have within a list.
#[test]
fn lists_and_texts() {
    let mut random = Random(9);
    let constants = ["", ",", ", ", "ab", "NULL", "a longer one, with more than 16 bytes"];
    for round in 0..300 {
        let pick = |random: &mut Random| constant_text(constants[random.below(constants.len())]);
        let joined = Joined { separator: pick(&mut random), null: (random.below(2) == 0).then(|| pick(&mut random)), in_brackets: random.below(2) == 0 };
        let split = SplitItems { separator: (random.below(4) > 0).then(|| pick(&mut random)), null: (random.below(2) == 0).then(|| pick(&mut random)) };
        let lists = lists(Type::Text, 20, &mut random);
        check(&TextFunction::List(ListFunction { of: Type::Text, kind: ListKind::Joined(joined) }), &lists, &Views::new(&lists, &mut random), round % 5 == 0, |_| true);

        let parts = ["a", "b", "ab", ",", ", ", "NULL", "null", " ", "'", "\\", "\"", "[", "]", "(", ")", "{", "}", ":", "=", "\t", "ü", "€", "😀", "a longer one, with more than 16 bytes", "0123456789"];
        let texts: Vec<Vec<u8>> = (0..40).map(|_| (0..random.below(6)).flat_map(|_| parts[random.below(parts.len())].bytes()).collect()).collect();
        let views = Views::new(&texts, &mut random);
        check(&TextFunction::List(ListFunction { of: Type::Text, kind: ListKind::SplitItems(split) }), &texts, &views, round % 5 == 0, |_| true);
        check(&TextFunction::Quote, &texts, &views, round % 5 == 0, |_| true);
        let texts: Vec<Vec<u8>> = texts.into_iter().map(|text| [&text[..], &[random.below(40) as u8][..random.below(2)], &text[..text.len() / 2]].concat()).collect();
        check(&TextFunction::JsonString, &texts, &Views::new(&texts, &mut random), round % 5 == 0, |_| true);
    }
    let split = |text: &str, separator: Option<&str>, null: Option<&str>| {
        let split = SplitItems { separator: separator.map(constant_text), null: null.map(constant_text) };
        let list = ListFunction { of: Type::Text, kind: ListKind::OfItems }.apply_text(&split.apply(text.as_bytes()));
        let mut printed = String::new();
        write_list(&mut printed, List::new(Type::Text, &list)).unwrap();
        printed
    };
    // As in PostgreSQL.
    assert_eq!(split("a,b,,c,", Some(","), None), "[a, b, '', c, '']");
    assert_eq!(split("a,b,,c,", Some(","), Some("")), "[a, b, NULL, c, NULL]");
    assert_eq!(split("aü€", None, Some("ü")), "[a, NULL, €]");
    assert_eq!(split("a,b", Some(""), None), "['a,b']");
    assert_eq!(split("", Some(","), None), "[]");
}

/// The values of all lists as rows, with room for any number at once.
#[test]
fn values_as_rows() {
    let mut random = Random(7);
    for round in 0..60 {
        for of in types() {
            let lists = lists(of, 12, &mut random);
            let views = Views::new(&lists, &mut random);
            let counts: Vec<u32> = lists.iter().map(|list| (List::new(of, list).len() + random.below(3) * random.below(20)) as u32).collect();
            for (padded, interpreted) in [(false, false), (true, false), (round % 2 == 0, true)] {
                let most = 1 + random.below(80);
                let code = unnest(of, padded);
                let kernel = Kernel::new(&code.allocate(Pool::ALL));
                let width = of.stored().width();
                let (mut parents, mut values, mut present) = (vec![0u32; most + UNNEST_SLACK / 4], vec![0u8; most * width + UNNEST_SLACK], vec![0u8; most + UNNEST_SLACK]);
                let mut state = [UnnestState {
                    lists: views.all().as_ptr(), rows: lists.len(), counts: counts.as_ptr(), row: 0, done: 0, most,
                    parents: parents.as_mut_ptr(), values: values.as_mut_ptr(), present: present.as_mut_ptr(), has_nulls: 0,
                }];
                let place = state.as_ptr_range();
                let ranges = [views.ranges(), vec![range(&values), range(&present), bytes_of(&parents), bytes_of(&counts), place.start as usize..place.end as usize, compiler::unnest::memory()]].concat();
                let mut found: Vec<(u32, Option<Value>)> = vec![];
                loop {
                    let count = unsafe { if interpreted { code.interpret(&[state.as_mut_ptr() as u64], &ranges) as usize } else { kernel.function::<UnnestFn>()(state.as_mut_ptr()) } };
                    assert!(count <= most);
                    for i in 0..count {
                        let bytes = &values[i * width..][..width];
                        let value = match width {
                            4 => Value::Number(i32::from_le_bytes(bytes.try_into().unwrap()) as i64),
                            8 => Value::Number(i64::from_le_bytes(bytes.try_into().unwrap())),
                            _ => {
                                let text = text(bytes);
                                Value::Bytes(unsafe { text.bytes() }.to_vec())
                            }
                        };
                        assert!(present[i] == 1 || state[0].has_nulls != 0);
                        assert!(present[i] == 1 || matches!(&value, Value::Number(0)) || matches!(&value, Value::Bytes(bytes) if bytes.is_empty()));
                        found.push((parents[i], (present[i] == 1).then_some(value)));
                    }
                    if count < most {
                        break;
                    }
                }
                let expected = lists.iter().zip(&counts).enumerate().flat_map(|(row, (list, count))| {
                    let mut values: Vec<Option<Value>> = List::new(of, list).iter().map(|item| item.map(Value::new)).collect();
                    if padded {
                        values.resize(*count as usize, None);
                    }
                    values.into_iter().map(move |value| (row as u32, value))
                });
                assert_eq!(found, expected.collect::<Vec<_>>(), "{of}, padded: {padded}, interpreted: {interpreted}");
            }
        }
    }
}

/// `generate_series` as a list.
#[test]
fn lists_of_series() {
    let mut random = Random(11);
    for round in 0..200 {
        for of in [Type::Int64, Type::Timestamp] {
            let rows: Vec<Row> = (0..random.below(20)).map(|_| {
                let count = [0, 1, 2, 3, 4, 5, 9, 300][random.below(if round < 40 { 8 } else { 7 })];
                Row { texts: vec![], numbers: vec![random.below(1000) as i64 - 500, random.below(40) as i64 - 20, count], present: vec![] }
            }).collect();
            let expected = |row: &Row| {
                let [first, step, count] = row.numbers[..] else { unreachable!("there are three") };
                Some(list_of(of, &(0..count).map(|number| Some(Item::Number(first + number * step))).collect::<Vec<_>>()))
            };
            check_rows(RowFunction::List { of, kind: ListRow::Series }, &rows, round % 10 == 0, &mut random, &expected);
        }
    }
}

/// The rows and values of series, with room for any number at once.
#[test]
fn series_as_rows() {
    let mut random = Random(12);
    for round in 0..300 {
        for (of, unit) in [(Type::Int64, 1), (Type::Timestamp, 3_600_000_000), (Type::TimestampNs, 7_200_000_000_000)] {
            let direction = [1, -1][random.below(2)];
            let step = MonthStep { months: direction as i32 * [1, 2, 12, 37][random.below(4)], more: direction * unit * [0, 0, 1, 30][random.below(4)], zone: None, hours: 0 };
            // The same with days in a time zone, whose clocks change twice a year, or once for a whole day.
            let step = if of != Type::Int64 && random.below(3) == 0 {
                let day = if of == Type::Timestamp { DAY } else { DAY * 1000 };
                let zone = ["America/Sao_Paulo", "Europe/Warsaw", "Pacific/Apia", "Africa/Casablanca", "UTC"][random.below(5)];
                let (months, days) = [(0, 1), (0, 7), (1, 0), (1, 2), (12, 0)][random.below(5)];
                MonthStep { months: direction as i32 * months, more: direction * days * day, zone: Some(Zone::named(zone).unwrap()), hours: direction * unit * [0, 0, 5][random.below(3)] }
            } else {
                step
            };
            for with_months in [false, true].into_iter().filter(|with_months| of != Type::Int64 || !with_months) {
                let mut numbers = [vec![], vec![], vec![]];
                let mut expected: Vec<(u32, Option<i64>)> = vec![];
                let padded = random.below(2) == 0;
                for row in 0..random.below(12) as u32 {
                    let first = (random.below(40_000) as i64 - 20_000) * unit;
                    let mut values = vec![];
                    let other = if with_months {
                        let hours = [700, 70_000][random.below(2)];
                        let last = first + direction * unit * random.below(hours) as i64;
                        let is_there = random.below(5) > 0;
                        let mut next = Some(first).filter(|_| is_there);
                        while let Some(value) = next.filter(|value| if direction > 0 { *value <= last } else { *value >= last }) {
                            values.push(value);
                            next = step.after(value, of);
                        }
                        last
                    } else {
                        let step = random.below(20) as i64 - 10;
                        values.extend((0..[0, 1, 2, 5, 100][random.below(5)]).map(|number| first + number * step));
                        step
                    };
                    let count = if with_months { !values.is_empty() as i64 } else { values.len() as i64 };
                    numbers.iter_mut().zip([first, other, count]).for_each(|(numbers, number)| numbers.push(number));
                    expected.extend(values.iter().map(|value| (row, Some(*value))));
                    expected.extend((padded && values.is_empty()).then_some((row, None)));
                }
                let code = if with_months { months(of, step, padded) } else { series(padded) };
                let kernel = Kernel::new(&code.allocate(Pool::ALL));
                let most = 1 + random.below(80);
                for interpreted in [false, true].into_iter().filter(|interpreted| !interpreted || round % 10 == 0) {
                    let (mut parents, mut values, mut present) = (vec![0u32; most + UNNEST_SLACK / 4], vec![0i64; most + UNNEST_SLACK / 8], vec![0u8; most + UNNEST_SLACK]);
                    let [firsts, others, counts] = [0, 1, 2].map(|column| numbers[column].as_ptr());
                    let mut state = [SeriesState {
                        firsts, others, counts, rows: numbers[0].len(), row: 0, done: 0, value: 0, most,
                        parents: parents.as_mut_ptr(), values: values.as_mut_ptr().cast(), present: present.as_mut_ptr(), has_nulls: 0,
                    }];
                    let place = state.as_ptr_range();
                    let bytes = |numbers: &Vec<i64>| { let place = numbers.as_ptr_range(); place.start as usize..place.end as usize };
                    let ranges = [bytes(&numbers[0]), bytes(&numbers[1]), bytes(&numbers[2]), bytes(&values), range(&present), bytes_of(&parents), place.start as usize..place.end as usize];
                    let ranges = [ranges.to_vec(), step.zone.map_or(vec![], Zone::memory)].concat();
                    let mut found = vec![];
                    loop {
                        let count = unsafe { if interpreted { code.interpret(&[state.as_mut_ptr() as u64], &ranges) as usize } else { kernel.function::<SeriesFn>()(state.as_mut_ptr()) } };
                        assert!(count <= most);
                        found.extend((0..count).map(|i| {
                            let value = values[i];
                            assert!(!padded || present[i] == 1 || state[0].has_nulls != 0 && value == 0);
                            (parents[i], (!padded || present[i] == 1).then_some(value))
                        }));
                        if count < most {
                            break;
                        }
                    }
                    assert_eq!(found, expected, "{of}, {step:?}: {with_months}, padded: {padded}, interpreted: {interpreted}");
                }
            }
        }
    }
}

#[test]
fn numbers_that_are_the_same() {
    let mut random = Random(9);
    for of in types().into_iter().filter(|of| !of.is_text()) {
        let code = same(of);
        let kernel = Kernel::new(&code.allocate(Pool::ALL));
        let width = of.stored().width();
        for _ in 0..60 {
            let count = 1 + random.below(40);
            let number = |random: &mut Random| if let Value::Number(number) = value(of, random) { number } else { unreachable!("it's a number") };
            let numbers: Vec<i64> = (0..count.next_multiple_of(8)).map(|_| number(&mut random)).collect();
            let wanted = number(&mut random);
            // Zeros can have a sign in a column.
            let float = |number: i64| if width == 4 { f32::from_bits(number as u32) as f64 } else { f64::from_bits(number as u64) };
            let bytes: Vec<u8> = numbers.iter().flat_map(|number| {
                let sign = if of.is_float() && float(*number) == 0.0 { (random.below(2) as i64) << (width * 8 - 1) } else { 0 };
                (number | sign).to_le_bytes()[..width].to_vec()
            }).collect();
            let is_same = |number: &i64| if of.is_float() { float(*number) == float(wanted) } else { *number == wanted };
            let expected: Vec<bool> = numbers.iter().map(is_same).collect();
            let mut bits = vec![0x55u8; numbers.len() / 8 + 1];
            unsafe { kernel.function::<SameFn>()(bytes.as_ptr(), count, wanted as u64, bits.as_mut_ptr()) };
            let found = |bits: &[u8]| (0..numbers.len()).map(|i| bits[i / 8] >> (i % 8) & 1 == 1).collect::<Vec<_>>();
            assert_eq!((found(&bits), bits[numbers.len() / 8]), (expected.clone(), 0x55), "{of}");
            unsafe { code.interpret(&[bytes.as_ptr() as u64, count as u64, wanted as u64, bits.as_mut_ptr() as u64], &[range(&bytes), range(&bits)]) };
            assert_eq!(found(&bits), expected, "{of}, interpreted");
        }
    }
}

/// Lists whose values are in a column, one list after the other. Null and empty ones have a place there as well.
#[test]
fn values_of_a_column() {
    let mut random = Random(8);
    for round in 0..80 {
        for of in types() {
            // The levels: 0 for a list that's null, 1 for an empty one, 2 for a value that's null, and 3 for all others.
            let (mut column, mut levels, mut all) = (vec![], vec![], vec![]);
            let nulls = [0, 1, 5][random.below(3)];
            for _ in 0..1 + random.below(12) {
                let start = levels.len() as u32;
                let items = values(of, [1, 4, 20, 150][random.below(4)], &mut random).into_iter().map(|value| if nulls == 0 { Some(value.unwrap_or_else(|| self::value(of, &mut random))) } else { value });
                let items: Vec<Option<Value>> = items.collect();
                let is_null = items.is_empty() && random.below(2) == 0;
                levels.extend(items.iter().map(|value| 2 + value.is_some() as u8));
                column.extend(items.iter().cloned());
                if items.is_empty() {
                    levels.push(!is_null as u8);
                    column.push(None);
                }
                all.push(([start, levels.len() as u32], (!is_null).then_some(items)));
            }
            // Maybe only some of them are needed.
            if random.below(3) == 0 {
                all.retain(|_| random.below(2) == 0);
            }
            let can_have_nulls = nulls > 0 || random.below(3) == 0;
            let texts: Vec<Vec<u8>> = column.iter().map(|value| if let Some(Value::Bytes(bytes)) = value { bytes.clone() } else { vec![] }).collect();
            let views = Views::new(&texts, &mut random);
            let mut numbers: Vec<u8> = column.iter().flat_map(|value| {
                let number = if let Some(Value::Number(number)) = value { *number } else { 0 };
                // Columns can have any zero and any NaN.
                let float = if of == Type::Float32 { f32::from_bits(number as u32) as f64 } else { f64::from_bits(number as u64) };
                let sign = if of.is_float() && (float == 0.0 || float.is_nan()) && value.is_some() { (random.below(2) as i64) << (of.stored().width() * 8 - 1) } else { 0 };
                (number | sign).to_le_bytes()[..of.stored().width().min(8)].to_vec()
            }).collect();
            numbers.extend((0..RANGES_SLACK).map(|_| random.next() as u8));
            let mut valid: Vec<u8> = column.chunks(8).map(|values| values.iter().rev().fold(0, |byte, value| byte << 1 | value.is_some() as u8)).collect();
            valid.extend((0..8).map(|_| random.next() as u8));
            let (from, to): (Vec<u32>, Vec<u32>) = all.iter().map(|([from, to], _)| (*from, *to)).unzip();
            let expected: Vec<Vec<u8>> = all.iter().filter_map(|(_, items)| Some(list_of(of, &items.as_ref()?.iter().map(|value| value.as_ref().map(Value::item)).collect::<Vec<_>>()))).collect();

            let kind = if random.below(8) == 0 { RangesKind::Counts } else { RangesKind::Lists { of, can_have_nulls } };
            let code = ranges(kind);
            let kernel = Kernel::new(&code.allocate(Pool::ALL));
            for interpreted in [false, true].into_iter().take(1 + (round % 4 == 0) as usize) {
                let count = |list: &([u32; 2], _)| (list.0[1] - list.0[0]) as usize;
                let size = ranges_size(of, all.len(), all.iter().map(count).sum(), texts.iter().map(Vec::len).sum());
                let (mut strings, mut lists, mut list_levels) = (vec![0xa5u8; size], vec![Text::default(); all.len() + 1], vec![0x55u8; all.len() + 1]);
                let values = if of.is_text() { views.views.as_ptr().cast() } else { numbers.as_ptr() };
                let mut state = [RangesState {
                    values, valid: valid.as_ptr(), levels: levels.as_ptr(), from: from.as_ptr(), to: to.as_ptr(), count: all.len(), present: 1, filled: 2,
                    lists: lists.as_mut_ptr(), list_levels: list_levels.as_mut_ptr(), strings: strings.as_mut_ptr(),
                }];
                let written = if interpreted {
                    let (place, of_lists) = (state.as_ptr_range(), lists.as_ptr_range());
                    let ranges = [place.start as usize..place.end as usize, of_lists.start as usize..of_lists.end as usize, bytes_of(&from), bytes_of(&to), compiler::unnest::memory()];
                    let ranges = [views.ranges(), ranges.to_vec(), [&numbers, &valid, &levels, &strings, &list_levels].map(|bytes| range(bytes)).to_vec()].concat();
                    unsafe { code.interpret(&[state.as_mut_ptr() as u64], &ranges) as usize }
                } else {
                    unsafe { kernel.function::<RangesFn>()(state.as_mut_ptr()) }
                };
                assert_eq!(written, expected.len(), "{of}");
                for (list, expected) in lists.iter().zip(&expected) {
                    if kind == RangesKind::Counts {
                        assert_eq!(count_of(list) as usize, List::new(of, expected).len());
                        continue;
                    }
                    assert_eq!(unsafe { list.bytes() }, expected, "{of}, interpreted: {interpreted}");
                    assert!(list.has_address() || *list == Text::new(expected));
                }
                assert!(from.iter().zip(&list_levels).all(|(from, level)| levels[*from as usize] == *level));
                assert_eq!(list_levels[all.len()], 0x55);
            }
        }
    }
}

fn bytes_of(numbers: &[u32]) -> std::ops::Range<usize> {
    let range = numbers.as_ptr_range();
    range.start as usize..range.end as usize
}

/// What the order should be, without any keys. Null is larger than everything else.
fn order(a: List, b: List, of: Type) -> Ordering {
    let of_items = |a: Option<Item>, b: Option<Item>| match (a, b) {
        (Some(Item::Number(a)), Some(Item::Number(b))) if of.is_float() => float_order(a, of.stored()).cmp(&float_order(b, of.stored())),
        (Some(Item::Number(a)), Some(Item::Number(b))) => a.cmp(&b),
        (Some(Item::Bytes(a)), Some(Item::Bytes(b))) => if let Type::List(of) = of { order(List::new(*of, a), List::new(*of, b), *of) } else { a.cmp(b) },
        (a, b) => a.is_none().cmp(&b.is_none()),
    };
    a.iter().zip(b.iter()).map(|(a, b)| of_items(a, b)).find(|order| order.is_ne()).unwrap_or(a.len().cmp(&b.len()))
}

#[test]
fn keys_have_the_order_of_lists() {
    let mut random = Random(5);
    for of in types() {
        for round in 0..20 {
            let lists: Vec<Vec<u8>> = (0..40).map(|_| list(of, [3, 6, 20][round % 3], &mut random)).collect();
            for with_list in [false, true] {
                let keys: Vec<Vec<u8>> = lists.iter().map(|list| ListFunction { of, kind: ListKind::SortKey { with_list } }.apply_text(list)).collect();
                for (a, key_a) in lists.iter().zip(&keys) {
                    for (b, key_b) in lists.iter().zip(&keys) {
                        let [list_a, list_b] = [a, b].map(|list| List::new(of, list));
                        assert_eq!(key_a.cmp(key_b), order(list_a, list_b, of), "{list_a:?} and {list_b:?}");
                        assert_eq!(a == b, key_a == key_b);
                    }
                }
            }
        }
    }
}

#[test]
fn printed_like_in_duckdb() {
    let text = |text: &'static str| Some(Item::Bytes(text.as_bytes()));
    let printed = |of: Type, items: &[Option<Item>]| {
        let mut printed = String::new();
        write_list(&mut printed, List::new(of, &list_of(of, items))).unwrap();
        printed
    };
    let texts = [text("a"), text("b c"), text("x,y"), text(""), None, text("Null"), text("["), text("it's"), text(" lead"), text("back\\slash"), text("quo\"te"), text("end\t"), text("(")];
    assert_eq!(printed(Type::Text, &texts), r#"[a, b c, 'x,y', '', NULL, 'Null', '[', 'it\'s', ' lead', 'back\\slash', 'quo"te', 'end	', '(']"#);
    assert_eq!(printed(Type::Timestamp, &[Some(Item::Number(0)), None]), "['1970-01-01 00:00:00', NULL]");
    assert_eq!(printed(Type::Boolean, &[Some(Item::Number(1)), Some(Item::Number(0))]), "[true, false]");
    assert_eq!(printed(Type::Float64, &[Some(Item::Number((-0.0f64).to_bits() as i64)), Some(Item::Number(1.5f64.to_bits() as i64))]), "[0.0, 1.5]");
    let inner = list_of(Type::Text, &[text("a,b"), None]);
    assert_eq!(printed(Type::list(Type::Text), &[Some(Item::Bytes(&inner)), None, Some(Item::Bytes(&[0; 4]))]), "[['a,b', NULL], NULL, []]");
    assert_eq!(printed(Type::Json, &[text("{\"a\": 1}")]), "[{\"a\": 1}]");
}
