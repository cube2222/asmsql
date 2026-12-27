//! Compares the kernels for functions of lists with simple versions, and checks the order of lists.

mod kernels;

use backend::{Kernel, Pool};
use compiler::{
    Comparison, ConstantText, ListFunction, RowFunction, TextFunction, Type, float_order,
    lists::{ConstantItem, Item, Joined, List, ListKind, ListRow, SplitItems, item, list_of, same_float, write_list},
    unnest::{UNNEST_SLACK, UnnestFn, UnnestState, unnest},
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
