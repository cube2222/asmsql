//! Columns with structs, lists and maps in each other, for random files.

use crate::{
    common::{Random, TestColumn},
    random_columns::{random_column, random_small_column},
};
use compiler::lists::write_quoted;
use runtime::Type;
use std::ops::Range;

pub struct NestedColumn {
    pub name: String,
    pub node: Node,
}

/// Several values after each other. What's in a struct that isn't there has some as well, but nobody sees them.
pub enum Node {
    Values(TestColumn),
    /// Whether each of them is there, and their fields.
    Structs { present: Vec<bool>, fields: Vec<(String, Node)> },
    /// Where the values of each one are, or `None` for null.
    Lists { lists: Vec<Option<Range<usize>>>, values: Box<Node> },
    /// The same with a key for each value. It's never null, and all of them are different in a map.
    Maps { maps: Vec<Option<Range<usize>>>, keys: TestColumn, values: Box<Node> },
}

impl Node {
    pub fn is_null(&self, entry: usize) -> bool {
        match self {
            Node::Values(column) => column.values[entry].is_none(),
            Node::Structs { present, .. } => !present[entry],
            Node::Lists { lists, .. } => lists[entry].is_none(),
            Node::Maps { maps, .. } => maps[entry].is_none(),
        }
    }

    /// How it's printed on its own, or `None` for null.
    pub fn text(&self, entry: usize) -> Option<String> {
        (!self.is_null(entry)).then(|| match self {
            Node::Values(column) => column.value(entry).expect("it isn't null").to_string(),
            Node::Structs { fields, .. } => {
                let fields: Vec<String> = fields.iter().map(|(name, field)| format!("'{name}': {}", field.text_within(entry, true))).collect();
                format!("{{{}}}", fields.join(", "))
            }
            Node::Lists { lists, values } => {
                let values: Vec<String> = lists[entry].clone().expect("it isn't null").map(|entry| values.text_within(entry, false)).collect();
                format!("[{}]", values.join(", "))
            }
            Node::Maps { maps, keys, values } => {
                let entries = maps[entry].clone().expect("it isn't null").map(|entry| {
                    let mut key = String::new();
                    write_quoted(&mut key, &keys.value(entry).expect("it's never null").to_string()).unwrap();
                    format!("{key}={}", values.text_within(entry, true))
                });
                format!("{{{}}}", entries.collect::<Vec<String>>().join(", "))
            }
        })
    }

    pub fn text_within(&self, entry: usize, is_field: bool) -> String {
        let Some(text) = self.text(entry) else { return "NULL".into() };
        match self {
            // Only a list has JSON as it is.
            Node::Values(column) if column.ty != Type::Json || is_field => {
                let mut quoted = String::new();
                write_quoted(&mut quoted, &text).unwrap();
                quoted
            }
            _ => text,
        }
    }

    /// All fields that are only within structs, also those with structs or lists. Each one with its names.
    pub fn paths(&self) -> Vec<(Vec<&str>, &Node)> {
        let Node::Structs { fields, .. } = self else { return vec![(vec![], self)] };
        let of_fields = fields.iter().flat_map(|(name, field)| field.paths().into_iter().map(move |(names, node)| ([&[&name[..]], &names[..]].concat(), node)));
        [(vec![], self)].into_iter().chain(of_fields).collect()
    }

    /// Whether one of these is null, also because of what's around it.
    pub fn is_missing(&self, names: &[&str], entry: usize) -> bool {
        self.is_null(entry) || matches!((self, names), (Node::Structs { fields, .. }, [name, rest @ ..]) if fields.iter().any(|(other, field)| other == name && field.is_missing(rest, entry)))
    }

    /// Whether DuckDB prints some of it in another way.
    pub fn is_printed_differently(&self) -> bool {
        match self {
            // It leaves out the 0 of 0.5 if a decimal can't have anything else before the point, and changes spaces and escapes in JSON.
            Node::Values(TestColumn { ty: Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale }, .. }) => digits == scale,
            Node::Values(column) => column.ty == Type::Json,
            Node::Structs { fields, .. } => fields.iter().any(|(_, field)| field.is_printed_differently()),
            Node::Lists { values, .. } | Node::Maps { values, .. } => values.is_printed_differently(),
        }
    }
}

/// How many of ten are null.
fn random_nulls(random: &mut Random) -> usize {
    *random.pick(&[0, 0, 1, 5, 9, 10])
}

/// A column that's at most this deep, with this many rows. Its outermost level has structs if possible.
pub fn random_nested(number: usize, rows: usize, depth: usize, random: &mut Random) -> NestedColumn {
    NestedColumn { name: format!("nested{number}"), node: random_structs(rows, depth, false, random) }
}

fn random_node(entries: usize, depth: usize, in_list: bool, random: &mut Random) -> Node {
    let values = |random: &mut Random| Node::Values(if in_list { random_small_column(0, entries, random) } else { random_column(0, entries, random) });
    match random.below(7) {
        _ if depth == 0 => values(random),
        0 | 1 => random_structs(entries, depth, in_list, random),
        kind @ 2..=4 => {
            let (nulls, most) = (random_nulls(random), *random.pick(&[1, 2, 4, 10, 40]));
            // Files should stay small.
            let most = if entries * most > 40_000 { 2 } else { most };
            let mut end = 0;
            let mut list = || (random.below(10) >= nulls).then(|| {
                let start = end;
                end += random.below(most + 1);
                start..end
            });
            let lists: Vec<Option<Range<usize>>> = (0..entries).map(|_| list()).collect();
            let values = Box::new(random_node(end, depth - 1, true, random));
            if kind == 4 { Node::Maps { maps: lists, keys: random_keys(end, random), values } } else { Node::Lists { lists, values } }
        }
        _ => values(random),
    }
}

/// Of 50 keys in a row, no two are the same.
fn random_keys(entries: usize, random: &mut Random) -> TestColumn {
    const COUNT: usize = 53;
    let ty = *random.pick(&[Type::Text, Type::Text, Type::Int32, Type::Int64, Type::Date]);
    let factor = 1 + random.below(COUNT - 1);
    let start = random.below(1000) as i64 - 500;
    let number = |entry: usize| (entry * factor % COUNT) as i64;
    let texts = (0..COUNT).map(|number| format!("{}{number}", ["k", "a key ", "k=", "'k'", "{", "ż"][number % 6])).collect();
    TestColumn { texts, ..TestColumn::new("key", ty, (0..entries).map(|entry| Some(if ty == Type::Text { number(entry) } else { start + 7 * number(entry) })).collect(), false) }
}

fn random_structs(entries: usize, depth: usize, in_list: bool, random: &mut Random) -> Node {
    const NAMES: [&str; 7] = ["a", "b", "Other", "with space", "list", "element", "key"];
    let nulls = random_nulls(random);
    let present = (0..entries).map(|_| random.below(10) >= nulls).collect();
    let first = random.below(NAMES.len());
    let fields = (0..1 + random.below(4)).map(|number| (NAMES[(first + number) % NAMES.len()].to_string(), random_node(entries, depth - 1, in_list, random))).collect();
    Node::Structs { present, fields }
}
