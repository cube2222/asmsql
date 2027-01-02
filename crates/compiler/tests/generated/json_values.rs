//! Compares the kernels for values in JSON with what the texts were made from, and with simple versions.

use crate::common::{self, Row, applied, check_rows};
use backend::{Function, Kernel, Pool};
use compiler::{
    Bytes, JsonFunction, JsonRecord, RowFunction, TEXT_SLACK, TextFn, TextFunction, TextWork, Type, Zone, error_bytes,
    json_values::{Filter, Form, Found, JsonChange, Path, MISSING, MOST_TOGETHER, Shape, Step, find_kernel, is_valid, items::{self, ItemsFn, ItemsState, JsonItems}, path},
    lists::{Item, list_of},
    run_text,
};
use extension::Unread;
use std::{ffi::c_void, fmt::Debug, ops::Range, ptr::{null, null_mut}};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        random::next(&mut self.0)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }
}

/// A value, and how it's written.
struct Node {
    text: String,
    /// What it stands for without quotes. `None` for null.
    plain: Option<String>,
    values: Values,
}

enum Values {
    None,
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
}

const KEYS: [&str; 16] = [
    "a", "b", "key", "kex", "", "x y", "é", "key\"", "back\\slash", "a/b", "tab\t", "7 bytes", "a longer key", "one with 16 byte", "a key with more than 32 bytes in it", "😀",
];

fn space(random: &mut Random) -> &'static str {
    random.pick(&["", "", "", "", "", "", " ", "  ", "\t", "\n  ", " \r\n"])
}

fn string(text: &str, escapes_all: bool, random: &mut Random) -> String {
    let mut result = String::from("\"");
    for char in text.chars() {
        match char {
            '"' | '\\' => result.extend(['\\', char]),
            '\n' => result += "\\n",
            '\t' => result += "\\t",
            char if (char as u32) < 32 || escapes_all && random.below(3) == 0 => char.encode_utf16(&mut [0; 2]).iter().for_each(|unit| result += &format!("\\u{unit:04x}")),
            char => result.push(char),
        }
    }
    result + "\""
}

fn words(random: &mut Random) -> String {
    let words = ["a", "key", "\"key\":", "{", "}", "]", "[", ",", ":", "\\", "\"", "\n", "é", "😀", "null", " ", "some more text", "\u{1}"];
    let most = random.pick(&[2, 2, 5, 60]);
    let count = random.below(most);
    let mut word = || {
        let of = if random.below(3) > 0 { &words[14..17] } else { &words };
        random.pick(of)
    };
    (0..count).map(|_| word()).collect()
}

/// `escapes` says whether characters can be escaped that don't have to be.
fn node(depth: usize, escapes: bool, random: &mut Random) -> Node {
    let escapes_all = |random: &mut Random| escapes && random.below(6) == 0;
    match random.below(if depth == 0 { 6 } else { 12 }) {
        0 => Node { text: "null".into(), plain: None, values: Values::None },
        1 | 2 => {
            let plain = random.pick(&[
                "1", "0", "-0", "-12.5", "2.5", "3.5", "5.0", "-120.00e-1", "0.5E+1", "0e99999999999", "1e10", "123456789012345678", "9223372036854775807", "-9223372036854775808", "9223372036854775808", "18446744073709551615", "18446744073709551616", "123456789012345", "1234567890123456",
                "0.30000000000000004", "9999.995", "true", "false", "-1234567890.12345678901234567890E+100", "1E-7", "99999.4",
            ]).to_string();
            Node { text: plain.clone(), plain: Some(plain), values: Values::None }
        }
        3..6 => {
            let others = ["12", " 7 ", "-1.25", "2020-02-29", "2020-02-30", "2020-01-31 10:20:30.5", "2020-01-31T10:20:30Z", "true", "no", "x", "", "1e3", "nan", "7,5", "12]", "3}"];
            let plain = if random.below(3) == 0 { random.pick(&others).to_string() } else { words(random) };
            let all = escapes_all(random);
            Node { text: string(&plain, all, random), plain: Some(plain), values: Values::None }
        }
        kind => {
            let most = random.pick(&[1, 3, 5, 5, 30]);
            let count = random.below(most);
            let mut parts = vec![];
            let values = if kind % 2 == 0 {
                let values: Vec<Node> = (0..count).map(|_| node(depth - 1, escapes, random)).collect();
                parts.extend(values.iter().map(|value| value.text.clone()));
                Values::Array(values)
            } else {
                let values: Vec<(String, Node)> = (0..count).map(|_| (random.pick(&KEYS).to_string(), node(depth - 1, escapes, random))).collect();
                for (key, value) in &values {
                    let all = escapes_all(random);
                    parts.push(format!("{}{}:{}{}", string(key, all, random), space(random), space(random), value.text));
                }
                Values::Object(values)
            };
            let mut text = String::from(if kind % 2 == 0 { "[" } else { "{" }) + space(random);
            for (i, part) in parts.iter().enumerate() {
                text += &format!("{}{part}{}", if i > 0 { format!(",{}", space(random)) } else { String::new() }, space(random));
            }
            text += if kind % 2 == 0 { "]" } else { "}" };
            Node { plain: Some(text.clone()), text, values }
        }
    }
}

impl Node {
    fn get(&self, step: &Step) -> Option<&Node> {
        match (step, &self.values) {
            (Step::Key(key), Values::Object(values)) => values.iter().find(|(other, _)| **other == **key).map(|(_, value)| value),
            (Step::Position(at), Values::Array(values)) => usize::try_from(if *at < 0 { at + values.len() as i64 } else { *at }).ok().and_then(|at| values.get(at)),
            _ => None,
        }
    }

    /// The values in it if it has this shape, and their keys.
    fn parts(&self, shape: Shape) -> Vec<(Option<&str>, &Node)> {
        match &self.values {
            Values::Array(values) if shape != Shape::Object => values.iter().map(|value| (None, value)).collect(),
            Values::Object(values) if shape != Shape::Array => values.iter().map(|(key, value)| (Some(&key[..]), value)).collect(),
            _ => vec![],
        }
    }

    /// All values that a path leads to, which can have steps to several ones. `None` if there's a key that comes twice.
    fn all(&self, path: &[Step]) -> Option<Vec<&Node>> {
        let mut nodes = vec![self];
        for step in path {
            if nodes.iter().any(|node| node.is_ambiguous(step)) {
                return None;
            }
            let mut next: Vec<&Node> = vec![];
            for node in nodes {
                match step {
                    Step::Values(shape) => next.extend(node.parts(*shape).into_iter().map(|(_, value)| value)),
                    Step::Everything => {
                        let (mut all, mut done) = (vec![node], 0);
                        while done < all.len() {
                            all.extend(all[done].parts(Shape::Either).into_iter().map(|(_, value)| value));
                            done += 1;
                        }
                        next.extend(all);
                    }
                    step => next.extend(node.get(step)),
                }
            }
            nodes = next;
        }
        Some(nodes)
    }

    /// Whether any object in it has a key twice.
    fn has_same_keys(&self) -> bool {
        let has_two = |values: &[(String, Node)]| values.iter().enumerate().any(|(i, (key, _))| values[..i].iter().any(|(other, _)| other == key));
        matches!(&self.values, Values::Object(values) if has_two(values)) || self.parts(Shape::Either).iter().any(|(_, value)| value.has_same_keys())
    }

    /// Whether a key comes twice, in different spellings. Then the usual one counts, and not the first one.
    fn is_ambiguous(&self, step: &Step) -> bool {
        let (Step::Key(key), Values::Object(values)) = (step, &self.values) else { return false };
        values.iter().filter(|(other, _)| **other == **key).count() > 1 && self.text.contains("\\u")
    }
}

/// A path that often leads somewhere in at least one of these.
fn some_path(nodes: &[Node], random: &mut Random) -> Vec<Step> {
    let (mut steps, mut current) = (vec![], Some(&nodes[random.below(nodes.len())]));
    while random.below(5) > 0 && steps.len() < 6 {
        let step = match current.map(|node| &node.values) {
            Some(Values::Object(values)) if !values.is_empty() && random.below(8) > 0 => Step::Key(values[random.below(values.len())].0.as_str().into()),
            Some(Values::Array(values)) if !values.is_empty() && random.below(8) > 0 => Step::Position(random.below(values.len()) as i64 - if random.below(3) == 0 { values.len() as i64 } else { 0 }),
            _ if random.below(2) == 0 => Step::Key(random.pick(&KEYS).into()),
            _ => Step::Position(random.below(7) as i64 - 3),
        };
        current = current.and_then(|node| node.get(&step));
        steps.push(step);
    }
    steps
}

/// Strings, each at the end of its own memory, with something after it that looks like more of it.
struct Views {
    memory: Vec<Vec<u8>>,
    views: Vec<Bytes>,
}

impl Views {
    fn new(strings: &[Vec<u8>], random: &mut Random) -> Views {
        let mut slack = |len: usize| random.pick(&[&b"\"a\":1,"[..], b"}", b"]", b"\"", b"\\", b"\n", b" ", b"{\"key\":", b"5", b",", b":", b".", b"e5"]).iter().cycle().take(len).copied().collect::<Vec<u8>>();
        let memory: Vec<Vec<u8>> = strings.iter().map(|text| [&text[..], &slack(TEXT_SLACK)].concat()).collect();
        let mut views: Vec<Bytes> = memory.iter().zip(strings).map(|(memory, text)| Bytes::new(&memory[..text.len()])).collect();
        views.extend(slack(TEXT_SLACK).as_chunks::<16>().0.iter().map(|bytes| Bytes { first: u64::from_le_bytes(bytes[..8].try_into().unwrap()), rest: u64::from_le_bytes(bytes[8..].try_into().unwrap()) }));
        Views { memory, views }
    }

    fn ranges(&self) -> Vec<Range<usize>> {
        self.memory.iter().map(|memory| range(memory)).chain([range(&self.views)]).collect()
    }
}

fn range<T>(of: &[T]) -> Range<usize> {
    of.as_ptr() as usize..of.as_ptr() as usize + size_of_val(of)
}

/// A function with its kernel.
struct Compiled {
    function: TextFunction,
    code: Function,
    kernel: Kernel,
}

impl Compiled {
    fn new(function: TextFunction) -> Compiled {
        let code = function.generate();
        let kernel = Kernel::new(&code.allocate(Pool::ALL));
        Compiled { function, code, kernel }
    }

    /// Runs the kernel for all strings that are in there, and the interpreter as well, which checks what they read and write. `read` turns the
    /// two numbers of a result into something else while its strings exist. Also returns how many strings the kernel left out.
    fn run<R: PartialEq + Debug>(&self, strings: &[Vec<u8>], interpreted: bool, random: &mut Random, read: impl Fn(&Reader, Bytes) -> R) -> (Vec<R>, usize) {
        let views = Views::new(strings, random);
        let run = |interpreted: bool| {
            // Exactly as much as it says, with something in there from before.
            let size = self.function.work_size(strings.iter().map(Vec::len));
            let (mut memory, mut stack) = (vec![0xa5u8; size.strings], vec![0xa5u8; size.stack]);
            let mut work = [TextWork { strings: memory.as_mut_ptr(), stack: stack.as_mut_ptr(), bitmap: null_mut() }];
            let mut results = vec![Bytes { first: 7, rest: 7 }; strings.len()];
            let mut left_out = 0;
            if interpreted {
                let ranges = [views.ranges(), self.function.memory(), vec![range(&results), range(&work), range(&memory), range(&stack)]].concat();
                let mut start = 0;
                while start < strings.len() {
                    let arguments = [views.views[start..].as_ptr() as u64, (strings.len() - start) as u64, results[start..].as_mut_ptr() as u64, work.as_mut_ptr() as u64];
                    let left = unsafe { self.code.interpret(&arguments, &ranges) } as usize;
                    start = strings.len() - left;
                    if left > 0 {
                        unsafe { run_text(&self.function, leaves_all_out, || unreachable!("there's no other kernel"), &views.views[start..start + 1], results[start..].as_mut_ptr().cast(), &mut work[0]) };
                        (start, left_out) = (start + 1, left_out + 1);
                    }
                }
            } else {
                unsafe { run_text(&self.function, self.kernel.function(), || unreachable!("there's no other kernel"), &views.views[..strings.len()], results.as_mut_ptr().cast(), &mut work[0]) };
            }
            assert!(work[0].strings as usize <= range(&memory).end);
            // Without what comes after a text, because whoever uses the result needs some room after it as well.
            let texts = views.memory.iter().map(|memory| range(&memory[..memory.len() - TEXT_SLACK]));
            let reader = Reader { memory: texts.chain([range(&memory)]).collect() };
            (results.into_iter().map(|result| read(&reader, result)).collect::<Vec<R>>(), left_out)
        };
        let compiled = run(false).0;
        if !interpreted {
            return (compiled, 0);
        }
        let (others, left_out) = run(true);
        // If a text isn't valid, it matters whether the kernel did it, or the simple version because of the one before.
        for ((a, b), string) in compiled.iter().zip(&others).zip(strings).filter(|(_, string)| is_valid(string)) {
            assert_eq!(a, b, "{:?} of {} is different if it's interpreted", self.function, String::from_utf8_lossy(string));
        }
        (compiled, left_out)
    }

    /// The same for the functions of a text, of which there can be several.
    fn found(&self, strings: &[Vec<u8>], interpreted: bool, random: &mut Random) -> (Vec<Vec<Found>>, usize) {
        self.run(strings, interpreted, random, |reader, result| match &self.function {
            TextFunction::Json(function) => vec![reader.found(function, result)],
            TextFunction::JsonRecord(JsonRecord { functions }) => {
                let entries = reader.bytes(result).as_chunks::<16>().0;
                assert_eq!(entries.len(), functions.len());
                functions.iter().zip(entries).map(|(function, entry)| reader.found(function, text(entry))).collect()
            }
            other => unreachable!("{other:?} isn't about values in JSON"),
        })
    }
}

fn text(bytes: &[u8; 16]) -> Bytes {
    let [first, rest] = [&bytes[..8], &bytes[8..]].map(|bytes| u64::from_le_bytes(bytes.try_into().unwrap()));
    Bytes { first, rest }
}

/// Reads results, which have to be in this memory if they have an address.
struct Reader {
    memory: Vec<Range<usize>>,
}

impl Reader {
    fn bytes(&self, text: Bytes) -> &[u8] {
        let bytes = text.rest as usize..text.rest as usize + text.len();
        assert!(self.memory.iter().any(|range| range.start <= bytes.start && bytes.end <= range.end), "a result is somewhere else");
        unsafe { std::slice::from_raw_parts(text.rest as *const u8, text.len()) }
    }

    fn found(&self, function: &JsonFunction, result: Bytes) -> Found {
        match (result.rest, result.first) {
            (MISSING, 0) => Found::Nothing,
            _ if function.ty().is_text() => {
                let bytes = if result.has_address() { self.bytes(result).to_vec() } else { unsafe { result.bytes().to_vec() } };
                assert!(result.has_address() || result == Bytes::new(&bytes), "short strings have zeros after them");
                Found::Text(bytes)
            }
            (0, number) => Found::Number(number as i64),
            (error, _) => Found::Wrong(unsafe { error_bytes(error) }.to_vec()),
        }
    }
}

/// A kernel that can't do anything.
unsafe extern "C" fn leaves_all_out(_: *const Bytes, count: usize, _: *mut u8, _: *mut TextWork) -> usize {
    count
}

fn list_of_texts(of: Type, items: &[Option<String>]) -> Vec<u8> {
    list_of(of, &items.iter().map(|item| item.as_ref().map(|item| Item::Bytes(item.as_bytes()))).collect::<Vec<_>>())
}

/// What a function has to make of a value. `None` for casts, which are compared with the simple version.
fn expected(form: Form, node: Option<&Node>) -> Option<Found> {
    let Some(Node { text, plain, values }) = node else { return Some(Found::Nothing) };
    let first = text.as_bytes()[0];
    let is_number = first == b'-' || first.is_ascii_digit();
    let some = |is_some: bool, number: i64| if is_some { Found::Number(number) } else { Found::Nothing };
    Some(match form {
        Form::Json => Found::Text(text.clone().into_bytes()),
        Form::Text => plain.clone().map_or(Found::Nothing, |plain| Found::Text(plain.into_bytes())),
        Form::Whole if first == b'"' => return None,
        // These are all that a float has as well.
        Form::Whole if is_number && text.parse::<i64>().is_err() => {
            let float = text.parse::<f64>().unwrap();
            some(float.fract() == 0.0 && float.abs() < 1e18, float as i64)
        }
        Form::Whole => some(is_number || text == "true" || text == "false", text.parse().unwrap_or((text == "true") as i64)),
        Form::Length => Found::Number(if let Values::Array(values) = values { values.len() as i64 } else { 0 }),
        Form::Is(_) if first == b'n' => Found::Nothing,
        Form::Is(Shape::Array | Shape::Either) if first == b'[' => Found::Number(1),
        Form::Is(Shape::Object | Shape::Either) if first == b'{' => Found::Number(1),
        Form::Keys(shape) => {
            let keys = node?.parts(shape).into_iter().enumerate().map(|(place, (key, _))| Some(key.map_or_else(|| place.to_string(), String::from))).collect::<Vec<_>>();
            Found::Text(list_of_texts(Type::Text, &keys))
        }
        Form::PlainKind => Found::Text(match first {
            b'n' => "null",
            b't' | b'f' => "boolean",
            b'"' => "string",
            b'[' => "array",
            b'{' => "object",
            _ => "number",
        }.into()),
        Form::Kind => Found::Text(match first {
            b'n' => "NULL",
            b't' | b'f' => "BOOLEAN",
            b'"' => "VARCHAR",
            b'[' => "ARRAY",
            b'{' => "OBJECT",
            _ if text.parse::<u64>().is_err() && text.parse::<i64>().is_err() => "DOUBLE",
            b'-' => "BIGINT",
            _ => "UBIGINT",
        }.into()),
        _ => return None,
    })
}

#[test]
fn values_at_paths() {
    let mut random = Random(1);
    let (mut found, mut missing) = (0, 0);
    for round in 0..1500 {
        let escapes = round % 2 == 0;
        let nodes: Vec<Node> = (0..1 + random.below(20)).map(|_| node(random.pick(&[1, 2, 3, 5]), escapes, &mut random)).collect();
        let strings: Vec<Vec<u8>> = nodes.iter().map(|node| format!("{}{}{}", space(&mut random), node.text, space(&mut random)).into_bytes()).collect();
        let steps = some_path(&nodes, &mut random);
        let casts = [
            Type::TimestampTz(Zone::named("Europe/Warsaw").unwrap()), Type::TimestampTzNs(Zone::named("Asia/Kathmandu").unwrap()),
            Type::Boolean, Type::Int32, Type::Int64, Type::Float32, Type::Float64, Type::Date, Type::Time, Type::TimeNs, Type::Timestamp, Type::TimestampNs, Type::Decimal { digits: 9, scale: 2 }, Type::Decimal { digits: 18, scale: 4 }, Type::Decimal { digits: 4, scale: 0 },
        ].map(Form::Cast);
        let others = [Form::Whole, Form::Length, Form::Kind, Form::PlainKind, Form::Is(Shape::Array), Form::Is(Shape::Object), Form::Is(Shape::Either), Form::Keys(Shape::Object), Form::Keys(Shape::Either)];
        for form in [Form::Json, Form::Text, random.pick(&others), random.pick(&casts)] {
            let function = JsonFunction { path: steps.clone().into(), form };
            let compiled = Compiled::new(TextFunction::Json(function.clone()));
            let (results, left_out) = compiled.found(&strings, round % 5 == 0, &mut random);
            // Only these can be written in several ways that nobody expects, apart from numbers.
            let is_text = !is_unusual(form);
            let has_slash = steps.iter().any(|step| matches!(step, Step::Key(key) if key.contains('/')));
            assert!(left_out == 0 || !is_text || has_slash || strings.iter().any(|string| string.windows(2).any(|pair| pair == b"\\u")), "{function:?}");
            for ((root, string), result) in nodes.iter().zip(&strings).zip(&results) {
                let (mut node, mut is_ambiguous) = (Some(root), false);
                for step in &steps {
                    is_ambiguous |= node.is_some_and(|node| node.is_ambiguous(step));
                    node = node.and_then(|node| node.get(step));
                }
                if is_ambiguous {
                    continue;
                }
                let (shown, simple) = (String::from_utf8_lossy(string), function.apply(string));
                assert_eq!(result[0], simple, "{function:?} of {shown}");
                let is_missing = simple == Found::Nothing;
                if let Some(expected) = expected(form, node) {
                    assert_eq!(simple, expected, "{function:?} of {shown}, the simple version");
                }
                (found, missing) = (found + !is_missing as usize, missing + is_missing as usize);
            }
        }
    }
    assert!(found > 5000 && missing > 5000, "{found} and {missing}");
}

/// Whether the simple version does some values that nobody would call unusual: numbers and dates that are written in another way, or an error.
fn is_unusual(form: Form) -> bool {
    matches!(form, Form::Cast(_) | Form::Whole | Form::Kind | Form::Is(_) | Form::Keys(Shape::Either))
}

/// A path like [`some_path`], but with steps to several values in between.
fn several(nodes: &[Node], random: &mut Random) -> Vec<Step> {
    let mut steps = some_path(nodes, random);
    steps.truncate(random.pick(&[0, 1, 1, 2, 4]));
    for _ in 0..random.pick(&[1, 1, 1, 2, 3]) {
        let step = random.pick(&[Step::Values(Shape::Array), Step::Values(Shape::Array), Step::Values(Shape::Object), Step::Values(Shape::Either)]);
        steps.insert(random.below(steps.len() + 1), step);
    }
    if random.below(12) == 0 {
        steps.insert(random.below(steps.len() + 1), Step::Everything);
    }
    steps
}

/// The list that a function has to make. `None` if a key comes twice.
fn expected_list(function: &JsonFunction, node: &Node) -> Option<Found> {
    let texts: Vec<Option<String>> = node.all(&function.path)?.into_iter().map(|node| if function.form == Form::Text { node.plain.clone() } else { Some(node.text.clone()) }).collect();
    Some(Found::Text(list_of_texts(if function.form == Form::Text { Type::Text } else { Type::Json }, &texts)))
}

#[test]
fn several_values() {
    let mut random = Random(9);
    let (mut found, mut left_out) = (0, 0);
    for round in 0..2000 {
        let escapes = round % 3 == 0;
        let nodes: Vec<Node> = (0..1 + random.below(20)).map(|_| node(random.pick(&[1, 2, 3, 5]), escapes, &mut random)).collect();
        let strings: Vec<Vec<u8>> = nodes.iter().map(|node| format!("{}{}{}", space(&mut random), node.text, space(&mut random)).into_bytes()).collect();
        let function = JsonFunction { path: several(&nodes, &mut random).into(), form: random.pick(&[Form::Json, Form::Text]) };
        let (results, unusual) = Compiled::new(TextFunction::Json(function.clone())).found(&strings, round % 4 == 0, &mut random);
        // Only for nulls in a list of texts, keys that may be written in another way, and `..`.
        let is_usual = function.form == Form::Json && !escapes && !function.path.iter().any(|step| *step == Step::Everything || matches!(step, Step::Key(key) if key.contains(['/', '\u{1}'])));
        assert!(unusual == 0 || !is_usual || strings.iter().any(|string| string.windows(2).any(|pair| pair == b"\\u")), "{function:?}");
        left_out += unusual;
        for ((node, string), result) in nodes.iter().zip(&strings).zip(&results) {
            let Some(expected) = expected_list(&function, node) else { continue };
            let shown = String::from_utf8_lossy(string);
            assert_eq!(function.apply(string), expected, "{function:?} of {shown}, the simple version");
            assert_eq!(result[0], expected, "{function:?} of {shown}");
            found += (expected != Found::Text(vec![0; 4])) as usize;
        }
    }
    assert!(found > 1000 && left_out > 100, "{found} and {left_out}");
}

/// A condition that's often true for some of these values, but false or unknown for others.
fn condition(nodes: &[&Node], depth: usize, random: &mut Random) -> String {
    if depth > 0 {
        let [a, b] = [(); 2].map(|()| condition(nodes, depth - 1, random));
        return match random.below(7) {
            0 => format!("{a} && {b}"),
            1 => format!("{a} || {b}"),
            2 => format!("({a} || {b}) && {a}"),
            3 => format!("!({a})"),
            4 => format!("({a}) is unknown"),
            _ => a,
        };
    }
    let (mut path, mut keys, mut current) = (String::from("@"), vec![], Some(nodes[random.below(nodes.len())]));
    while random.below(4) > 0 && keys.len() < 3 {
        let key = match current.map(|node| &node.values) {
            Some(Values::Object(values)) if !values.is_empty() => values[random.below(values.len())].0.clone(),
            _ if random.below(4) == 0 => random.pick(&KEYS).to_string(),
            _ => break,
        };
        path += &format!(".\"{}\"", key.replace('\\', "\\\\").replace('"', "\\\""));
        keys.push(Step::Key(key[..].into()));
        current = current.and_then(|node| node.get(&keys[keys.len() - 1]));
    }
    // What another one has there.
    let other = keys.iter().try_fold(nodes[random.below(nodes.len())], |node, key| node.get(key));
    let other = other.filter(|node| random.below(3) > 0 && matches!(node.values, Values::None)).or(current.filter(|node| matches!(node.values, Values::None)));
    let constant = match other {
        Some(node) if random.below(5) > 0 => node.text.clone(),
        _ => random.pick(&["1", "2.5", "-12.5", "9007199254740993", "1e400", "null", "true", "false", "\"\"", "\"key\"", "\"a somewhat longer text\""]).to_string(),
    };
    let op = random.pick(&["==", "==", "!=", "<>", "<", "<=", ">", ">="]);
    match random.below(12) {
        0 => format!("exists({path})"),
        1 | 2 => {
            let plain = other.filter(|node| node.text.starts_with('"')).and_then(|node| node.plain.clone()).unwrap_or("key".into());
            let start: String = plain.chars().take(random.below(20)).collect();
            format!("{path} starts with {}", string(&start, false, random))
        }
        3 => format!("{constant} {op} {path}"),
        4 if random.below(3) == 0 => format!("{path} {op} @.key"),
        _ => format!("{path} {op} {constant}"),
    }
}

/// A function with a condition in its path, or one that says whether it's true.
fn with_condition(nodes: &[Node], random: &mut Random) -> JsonFunction {
    let mut steps = some_path(nodes, random);
    steps.truncate(random.pick(&[0, 0, 0, 1, 1, 2]));
    let holds = random.below(4) == 0;
    if !holds && random.below(4) > 0 {
        steps.push(Step::Values(Shape::Array));
    }
    let mut about: Vec<&Node> = nodes.iter().filter_map(|node| node.all(&steps)).flatten().collect();
    if about.is_empty() {
        about = nodes.iter().collect();
    }
    let depth = random.pick(&[0, 0, 1, 2]);
    let text = condition(&about, depth, random);
    if holds {
        let filter = Filter::alone(&text.replace('@', "$")).unwrap_or_else(|reason| panic!("{text}: {reason}"));
        steps.push(Step::Filter(filter.into()));
        return JsonFunction { path: steps.into(), form: Form::Holds };
    }
    steps.extend(path(&format!("$ ? ({text})")).unwrap_or_else(|reason| panic!("{text}: {reason}")));
    if random.below(3) == 0 {
        steps.push(Step::Key(random.pick(&KEYS).into()));
        steps.extend((random.below(4) == 0).then_some(Step::Position(0)));
    }
    JsonFunction { path: steps.into(), form: random.pick(&[Form::Json, Form::Text, Form::Some]) }
}

/// Paths with conditions, compared with the simple version. That one is compared with other engines in the tests of whole queries.
#[test]
fn conditions() {
    let mut random = Random(12);
    let (mut found, mut left_out, mut all) = (0, 0, 0);
    for round in 0..4000 {
        let (escapes, is_damaged) = (round % 4 == 0, round % 5 == 0);
        let nodes: Vec<Node> = (0..1 + random.below(20)).map(|_| node(random.pick(&[1, 2, 2, 3, 5]), escapes, &mut random)).collect();
        let strings: Vec<Vec<u8>> = nodes.iter().map(|node| format!("{}{}{}", space(&mut random), node.text, space(&mut random)).into_bytes()).collect();
        let function = with_condition(&nodes, &mut random);
        let compiled = Compiled::new(TextFunction::Json(function.clone()));
        if is_damaged {
            let strings: Vec<Vec<u8>> = strings.iter().map(|string| damage(string, &mut random)).collect();
            compiled.found(&strings, true, &mut random);
        }
        let (results, unusual) = compiled.found(&strings, round % 3 == 0, &mut random);
        if round % 3 == 0 && !escapes {
            (left_out, all) = (left_out + unusual, all + strings.len());
        }
        for ((node, string), result) in nodes.iter().zip(&strings).zip(&results) {
            if node.text.contains("\\u") && node.has_same_keys() {
                continue;
            }
            let expected = function.apply(string);
            assert_eq!(result[0], expected, "{function:?} of {}", String::from_utf8_lossy(string));
            found += ![Found::Nothing, Found::Number(0), Found::Text(vec![0; 4])].contains(&expected) as usize;
        }

        // The same right in the lines of a file.
        let lines: Vec<Option<Vec<u8>>> = nodes.iter().map(|node| (random.below(10) > 0).then(|| (node.text.replace('\n', " ") + ", \"key\": [5]}").into_bytes())).collect();
        let results = InLines::new(&lines, &mut random).find(std::slice::from_ref(&function), round % 6 == 0);
        for (node, (line, result)) in nodes.iter().zip(lines.iter().zip(&results)).filter(|(node, _)| !node.text.contains("\\u") || !node.has_same_keys()) {
            if let (Some(line), Some(result)) = (line, result) {
                assert_eq!(result[0], function.apply(node.text.replace('\n', " ").as_bytes()), "{function:?} of {}", String::from_utf8_lossy(line));
            }
        }
    }
    assert!(found > 2000 && left_out * 2 < all, "{found} found, and {left_out} of {all} left out");
}

/// The other texts for a change of these values.
fn others_for(change: JsonChange, nodes: &[Node], random: &mut Random) -> Vec<Vec<u8>> {
    let texts = |texts: Vec<String>| list_of_texts(Type::Text, &texts.into_iter().map(Some).collect::<Vec<_>>());
    match change {
        JsonChange::WithoutNulls | JsonChange::Pretty => vec![],
        JsonChange::Join | JsonChange::Patch => {
            // Mostly a small object.
            let value = match random.below(4) {
                0 => node(2, false, random).text,
                1 => nodes[random.below(nodes.len())].text.clone(),
                _ => {
                    let members: Vec<String> = (0..random.below(5)).map(|_| format!("{}{}:{}{}{}", string(random.pick(&KEYS), false, random), space(random), space(random), node(random.below(2), false, random).text, space(random))).collect();
                    format!("{{{}{}}}", space(random), members.join(","))
                }
            };
            vec![value.into_bytes()]
        }
        JsonChange::WithoutKeys => {
            let keys = |random: &mut Random| match &nodes[random.below(nodes.len())].values {
                Values::Object(values) if !values.is_empty() => values[random.below(values.len())].0.clone(),
                Values::Array(values) if !values.is_empty() => values[random.below(values.len())].plain.clone().unwrap_or_default(),
                _ => random.pick(&KEYS).to_string(),
            };
            vec![texts((0..random.pick(&[1, 1, 1, 0, 2, 5])).map(|_| keys(random)).collect())]
        }
        JsonChange::Without(how) | JsonChange::With { path: how, .. } => {
            let mut steps = some_path(nodes, random);
            if random.below(3) == 0 {
                steps.truncate(random.below(3));
                steps.push(if random.below(2) == 0 { Step::Key(random.pick(&KEYS).into()) } else { Step::Position(random.below(12) as i64 - 4) });
            }
            let step = |step: &Step, random: &mut Random| match (step, how) {
                (Step::Key(key), Path::Texts) => key.to_string(),
                (Step::Key(key), Path::Marked) => format!("{}{key}", random.pick(&[".", ".", "/"])),
                (Step::Position(place), Path::Texts) => place.to_string(),
                (Step::Position(place), Path::Marked) => if random.below(6) == 0 { "[#".into() } else { format!("{}{place}", random.pick(&["[", "[", "/"])) },
                _ => unreachable!("each one leads to a single value"),
            };
            let path = texts(steps.iter().map(|part| step(part, random)).collect());
            let new = node(1, false, random).text.into_bytes();
            if let JsonChange::Without(_) = change { vec![path] } else { vec![path, new] }
        }
        JsonChange::Insert { .. } => others_for(JsonChange::With { path: Path::Texts, replaces: true, adds: true }, nodes, random),
    }
}

/// Kernels that change values, compared with the simple version. That one is compared with other engines in the tests of whole queries.
#[test]
fn changes() {
    let mut random = Random(13);
    let mut counts = std::collections::BTreeMap::<String, [usize; 3]>::new();
    for round in 0..6000 {
        let escapes = round % 4 == 0;
        // Mostly objects and arrays that aren't empty.
        let nodes: Vec<Node> = (0..1 + random.below(20)).map(|_| {
            let mut one = || node(random.pick(&[1, 2, 2, 3, 5]), escapes, &mut random);
            (0..3).map(|_| one()).find(|node| !node.parts(Shape::Either).is_empty()).unwrap_or_else(one)
        }).collect();
        let how = random.pick(&[Path::Texts, Path::Marked]);
        let change = match random.below(9) {
            0 | 1 => JsonChange::With { path: how, replaces: random.below(4) > 0, adds: random.below(3) > 0 },
            2 => JsonChange::Without(how),
            3 => JsonChange::Insert { is_after: random.below(2) == 0 },
            4 => JsonChange::WithoutKeys,
            5 | 6 => JsonChange::Join,
            7 => JsonChange::Patch,
            _ => JsonChange::WithoutNulls,
        };
        let is_constant = random.below(3) == 0;
        let others = others_for(change, &nodes, &mut random);
        let rows: Vec<Row> = nodes.iter().map(|node| {
            let text = if random.below(30) == 0 { String::new() } else { format!("{}{}{}", space(&mut random), node.text, space(&mut random)) };
            let others = if is_constant { others.clone() } else { others_for(change, std::slice::from_ref(node), &mut random) };
            Row { texts: [vec![text.into_bytes()], others].concat(), ..Row::default() }
        }).collect();
        let function = RowFunction::Json(change);
        let mut others = common::Random(random.next());
        let interpreted = round % 3 == 0;
        let left_out = check_rows(function, &rows, interpreted, &mut others, &|row| Some(applied(function, row)));
        if interpreted && !escapes {
            let count = counts.entry(format!("{change:?}").chars().take_while(|char| char.is_alphabetic()).collect()).or_default();
            let changed = rows.iter().filter(|row| applied(function, row) != JsonChange::WithoutKeys.apply(&[&row.texts[0], b""])).count();
            (count[0], count[1], count[2]) = (count[0] + left_out, count[1] + changed, count[2] + rows.len());
        }

        // Whatever is broken can only have another result.
        let broken: Vec<Row> = rows.iter().map(|row| {
            let mut texts = row.texts.clone();
            let number = if let JsonChange::Join | JsonChange::Patch = change { random.below(2) } else { 0 };
            texts[number] = damage(&texts[number], &mut random);
            Row { texts, ..Row::default() }
        }).collect();
        common::interpret_rows(function, &broken, &mut others);
    }
    // Each with how many the kernel left out, how many were changed, and how many there were.
    assert!(counts.values().all(|[left_out, changed, all]| left_out * 3 < all * 2 && changed * 20 > *all), "{counts:?}");
}

/// The same right in the lines of a file, also if these are broken.
#[test]
fn several_values_in_lines() {
    let mut random = Random(10);
    let (mut found, mut left_out) = (0, 0);
    for round in 0..2000 {
        let is_damaged = round % 3 == 0;
        let nodes: Vec<Node> = (0..1 + random.below(20)).map(|_| node(random.pick(&[1, 2, 3, 5]), round % 4 == 0, &mut random)).collect();
        let values: Vec<Option<Vec<u8>>> = nodes.iter().map(|node| (random.below(10) > 0).then(|| node.text.replace('\n', " ").into_bytes())).collect();
        let mut line = |value: &Vec<u8>| {
            let after = random.pick(&["}", ",\"b\":5}", " , \"a\" : [1, {\"key\": 2}]}", "}  ", "\t}\r", ", \"key\": \"a { \\\" string\"}"]);
            let line = [value, after.as_bytes()].concat();
            if is_damaged { damage(&line, &mut random).into_iter().map(|byte| if byte == b'\n' { b' ' } else { byte }).collect() } else { line }
        };
        let lines: Vec<Option<Vec<u8>>> = values.iter().map(|value| value.as_ref().map(&mut line)).collect();
        let function = if random.below(8) == 0 {
            JsonFunction { path: some_path(&nodes, &mut random).into(), form: Form::Keys(random.pick(&[Shape::Object, Shape::Either])) }
        } else {
            JsonFunction { path: several(&nodes, &mut random).into(), form: random.pick(&[Form::Json, Form::Text]) }
        };
        let results = InLines::new(&lines, &mut random).find(std::slice::from_ref(&function), round % 5 == 0);
        for ((node, (value, line)), result) in nodes.iter().zip(values.iter().zip(&lines)).zip(&results) {
            let (Some(value), Some(line)) = (value, line) else {
                assert!(*result == Some(vec![Found::Nothing]) || function.path.contains(&Step::Everything));
                continue;
            };
            let Some(result) = result else {
                left_out += 1;
                continue;
            };
            if is_damaged {
                assert!(has_end(line) || !matches!(line.first(), Some(b'[' | b'{')), "{function:?} of {}", String::from_utf8_lossy(line));
                continue;
            }
            if node.all(&function.path).is_some() {
                let simple = function.apply(value);
                assert_eq!(result[0], simple, "{function:?} of {}", String::from_utf8_lossy(line));
                found += (simple != Found::Text(vec![0; 4])) as usize;
            }
        }
    }
    assert!(found > 1000 && left_out > 100, "{found} and {left_out}");
}

/// Several functions of the same texts, with paths that often start in the same way.
#[test]
fn records() {
    let mut random = Random(6);
    let mut found = 0;
    for round in 0..800 {
        let nodes: Vec<Node> = (0..1 + random.below(20)).map(|_| node(random.pick(&[1, 2, 3, 5]), round % 3 == 0, &mut random)).collect();
        let strings: Vec<Vec<u8>> = nodes.iter().map(|node| format!("{}{}", node.text, space(&mut random)).into_bytes()).collect();
        let (count, mut functions) = (random.pick(&[2, 2, 3, 5, 9, MOST_TOGETHER]), Vec::<JsonFunction>::new());
        while functions.len() < count {
            let mut path = some_path(&nodes, &mut random);
            if let Some(other) = functions.last().filter(|_| random.below(3) == 0) {
                path = other.path.iter().take(random.below(3)).cloned().chain(path.into_iter().take(2)).collect();
            }
            functions.push(JsonFunction { path: path.into(), form: random.pick(&FORMS) });
        }
        let compiled = Compiled::new(TextFunction::JsonRecord(JsonRecord { functions: functions.clone().into() }));
        let (results, _) = compiled.found(&strings, round % 5 == 0, &mut random);
        for ((root, string), result) in nodes.iter().zip(&strings).zip(&results) {
            for (function, result) in functions.iter().zip(result) {
                let mut node = Some(root);
                let is_ambiguous = function.path.iter().any(|step| {
                    let is_ambiguous = node.is_some_and(|node| node.is_ambiguous(step));
                    node = node.and_then(|node| node.get(step));
                    is_ambiguous
                });
                if !is_ambiguous {
                    let simple = function.apply(string);
                    found += (simple != Found::Nothing) as usize;
                    assert_eq!(*result, simple, "{function:?} of {}, together with {functions:?}", String::from_utf8_lossy(string));
                }
            }
        }
    }
    assert!(found > 5000, "{found}");
}

/// Rows for the values of arrays, with any functions of them, and any number of rows at once.
#[test]
fn rows_of_arrays() {
    let mut random = Random(16);
    let (mut found, mut errors) = (0, 0);
    for round in 0..1500 {
        let is_damaged = round % 4 == 3;
        let nodes: Vec<Node> = (0..1 + random.below(20)).map(|_| {
            let mut parts = vec![];
            for _ in 0..random.pick(&[0, 1, 3, 3, 40]) {
                parts.push(node(random.pick(&[0, 1, 1, 1, 3]), round % 3 == 0, &mut random));
            }
            let separators: Vec<String> = parts.iter().map(|part| format!("{}{}{}", space(&mut random), part.text, space(&mut random))).collect();
            let text = format!("[{}]", if parts.is_empty() { space(&mut random).to_string() } else { separators.join(",") });
            Node { plain: Some(text.clone()), text, values: Values::Array(parts) }
        }).collect();
        let strings: Vec<Vec<u8>> = nodes.iter().map(|node| {
            let text = match random.below(if round % 5 == 0 { 10 } else { 40 }) {
                0 => "null".into(),
                1 => String::new(),
                2 if round % 10 == 0 => random.pick(&["5", "{\"a\": 1}", "\"[1]\""]).into(),
                _ => format!("{}{}{}", space(&mut random), node.text, space(&mut random)),
            };
            if is_damaged { damage(text.as_bytes(), &mut random) } else { text.into_bytes() }
        }).collect();
        let all: Vec<&Node> = nodes.iter().flat_map(|node| node.parts(Shape::Array)).map(|(_, value)| value).collect();
        let key = |random: &mut Random| {
            let objects: Vec<&str> = if all.is_empty() { vec![] } else { all[random.below(all.len())].parts(Shape::Object).into_iter().filter_map(|(key, _)| key).collect() };
            Step::Key(if objects.is_empty() || random.below(5) == 0 { random.pick(&KEYS) } else { random.pick(&objects) }.into())
        };
        let items = if random.below(3) == 0 {
            JsonItems::Found { keys: (0..random.below(3)).map(|_| key(&mut random)).collect(), form: random.pick(&[Form::Json, Form::Text]) }
        } else {
            let count = random.pick(&[0, 1, 1, 2, 3, 7]);
            let functions: Vec<JsonFunction> = (0..count).map(|_| {
                let others = if random.below(4) == 0 && !all.is_empty() { some_path(&nodes, &mut random) } else { vec![] };
                JsonFunction { path: [key(&mut random)].into_iter().chain(others).collect(), form: random.pick(&FORMS) }
            }).collect();
            JsonItems::All { with_items: functions.is_empty() || random.below(2) == 0, functions: functions.into() }
        };
        let most = random.pick(&[1, 2, 7, 64, 500]);
        let results = [false, true].map(|interpreted| if interpreted && round % 5 > 0 { None } else { Some(rows_of(&items, &strings, most, interpreted, &mut random)) });
        if let [Some(compiled), Some(interpreted)] = &results {
            assert!(is_damaged || compiled == interpreted, "{items:?} is different if it's interpreted");
        }
        if is_damaged {
            continue;
        }
        // What's expected of each value, one after the other.
        let (mut expected, mut error, mut is_ambiguous) = (vec![], None, false);
        for (row, string) in strings.iter().enumerate() {
            match (JsonFunction { path: [].into(), form: Form::Is(Shape::Array) }).apply(string) {
                Found::Wrong(wrong) => {
                    error = Some(wrong);
                    break;
                }
                Found::Nothing => continue,
                _ => {}
            }
            for (_, value) in nodes[row].parts(Shape::Array) {
                let text = value.text.as_bytes();
                let keys = |path: &[Step]| {
                    let mut node = Some(value);
                    path.iter().any(|step| {
                        let is_ambiguous = node.is_some_and(|node| node.is_ambiguous(step));
                        node = node.and_then(|node| node.get(step));
                        is_ambiguous
                    })
                };
                match &items {
                    JsonItems::All { functions, with_items } => {
                        is_ambiguous |= functions.iter().any(|function| keys(&function.path));
                        expected.push((row, with_items.then(|| Found::Text(text.to_vec())), functions.iter().map(|function| function.apply(text)).collect()));
                    }
                    JsonItems::Found { keys: path, form } => {
                        is_ambiguous |= keys(path);
                        if (JsonFunction { path: path.clone(), form: Form::Json }).apply(text) != Found::Nothing {
                            expected.push((row, Some(JsonFunction { path: path.clone(), form: *form }.apply(text)), vec![]));
                        }
                    }
                }
            }
        }
        if !is_ambiguous {
            found += expected.len();
            errors += error.is_some() as usize;
            let expected = error.map_or(Ok(expected), Err);
            assert_eq!(results[0].as_ref().unwrap(), &expected, "{items:?} of {}", strings.iter().map(|string| String::from_utf8_lossy(string)).collect::<Vec<_>>().join("\n"));
        }
    }
    assert!(found > 20_000 && errors > 10, "{found} and {errors}");
}

/// The row of each value, the value if it's needed, and what the functions make of it.
type ItemRow = (usize, Option<Found>, Vec<Found>);

fn rows_of(items: &JsonItems, strings: &[Vec<u8>], most: usize, interpreted: bool, random: &mut Random) -> Result<Vec<ItemRow>, Vec<u8>> {
    let code = items::kernel(items);
    let kernel = Kernel::new(&code.allocate(Pool::ALL));
    let views = Views::new(strings, random);
    let (functions, with_items) = if let JsonItems::All { functions, with_items } = items { (&functions[..], *with_items) } else { (&[][..], true) };
    let of_items = JsonFunction { path: [].into(), form: if let JsonItems::Found { form, .. } = items { *form } else { Form::Json } };
    let (mut parents, mut values, mut records) = (vec![0u32; most], vec![Bytes::default(); if with_items { most } else { 0 }], vec![Bytes::default(); most * functions.len()]);
    let mut memory = vec![0xa5u8; items.strings(strings.iter().map(Vec::len).sum(), most)];
    let mut state = ItemsState {
        texts: views.views.as_ptr(), rows: strings.len(), row: 0, at: null(), most, parents: parents.as_mut_ptr(), items: values.as_mut_ptr(), records: records.as_mut_ptr(), has_nulls: 0,
        work: TextWork { strings: null_mut(), stack: null_mut(), bitmap: null_mut() },
    };
    let mut rows = vec![];
    loop {
        (state.work.strings, state.has_nulls) = (memory.as_mut_ptr(), 0);
        let count = if interpreted {
            let ranges = [views.ranges(), items.memory(), vec![range(&parents), range(&values), range(&records), range(&memory), range(std::slice::from_ref(&state))]].concat();
            thread_local!(static INTERPRETED: std::cell::RefCell<Option<(Function, Vec<Range<usize>>)>> = const { std::cell::RefCell::new(None) });
            INTERPRETED.set(Some((items::kernel(items), ranges)));
            unsafe extern "C" fn interpret(state: *mut ItemsState) -> usize {
                INTERPRETED.with_borrow(|code| {
                    let (code, ranges) = code.as_ref().unwrap();
                    unsafe { code.interpret(&[state as u64], ranges) as usize }
                })
            }
            unsafe { items::run(items, true, interpret, &mut state)? }
        } else {
            unsafe { items::run(items, true, kernel.function::<ItemsFn>(), &mut state)? }
        };
        assert!(state.work.strings as usize <= range(&memory).end);
        let texts = views.memory.iter().map(|memory| range(&memory[..memory.len() - TEXT_SLACK]));
        let reader = Reader { memory: texts.chain([range(&memory)]).collect() };
        for number in 0..count {
            let item = with_items.then(|| reader.found(&of_items, values[number]));
            assert!(item != Some(Found::Nothing) || state.has_nulls != 0);
            rows.push((parents[number] as usize, item, functions.iter().zip(&records[number * functions.len()..]).map(|(function, result)| reader.found(function, *result)).collect()));
        }
        if count < most {
            return Ok(rows);
        }
    }
}

/// If all results are new strings that are nearly as long as the texts, there's hardly any memory left for something else.
#[test]
fn records_with_new_strings() {
    let text = |i: usize| format!("\"{}\\n\"", "x".repeat(60 + i % 50)).into_bytes();
    let strings: Vec<Vec<u8>> = (0..200).map(text).collect();
    for count in [2, 5, MOST_TOGETHER] {
        let functions: Vec<JsonFunction> = (0..count).map(|_| JsonFunction { path: [].into(), form: Form::Text }).collect();
        let compiled = Compiled::new(TextFunction::JsonRecord(JsonRecord { functions: functions.clone().into() }));
        let (results, _) = compiled.found(&strings, true, &mut Random(8));
        for (string, result) in strings.iter().zip(results) {
            assert_eq!(result, vec![functions[0].apply(string); count]);
        }
    }
}

/// Where JSON starts in some lines, and where these end. The last one is followed by [`TEXT_SLACK`] bytes, and all others by the next line.
struct InLines {
    memory: Vec<u8>,
    texts: Vec<Unread>,
}

impl InLines {
    /// Each line is a value and what comes after it. `None` is a line without it.
    fn new(lines: &[Option<Vec<u8>>], random: &mut Random) -> InLines {
        let (mut memory, mut places) = (vec![], vec![]);
        for line in lines {
            memory.extend_from_slice(random.pick(&["{\"n\":", "{\"a\": \"key\", \"n\": ", "{\"key\": [{\"key\":"]).as_bytes());
            let start = memory.len();
            memory.extend_from_slice(line.as_deref().unwrap_or_default());
            places.push(if line.is_some() { start } else { memory.len() }..memory.len());
            memory.push(b'\n');
        }
        memory.extend(random.pick(&[&b"{\"a\": 1, \"key\": "[..], b"}", b"\"", b"\\", b"]\n"]).iter().cycle().take(TEXT_SLACK));
        let texts = places.into_iter().map(|place| Unread { start: memory[place.start..].as_ptr(), end: memory[place.end..].as_ptr() }).collect();
        InLines { memory, texts }
    }

    /// Runs the kernel for several functions, and also in the interpreter. Returns `None` for each text that they leave out.
    fn find(&self, functions: &[JsonFunction], interpreted: bool) -> Vec<Option<Vec<Found>>> {
        let function = if let [function] = functions { TextFunction::Json(function.clone()) } else { TextFunction::JsonRecord(JsonRecord { functions: functions.into() }) };
        let (code, width) = (find_kernel(functions, true), size_of::<Bytes>());
        let kernel = Kernel::new(&code.allocate(Pool::ALL));
        let run = |interpreted: bool| {
            let size = function.work_size(self.texts.iter().map(|text| text.end as usize - text.start as usize));
            let (mut memory, mut stack) = (vec![0xa5u8; size.strings], vec![0xa5u8; size.stack]);
            let mut work = [TextWork { strings: memory.as_mut_ptr(), stack: stack.as_mut_ptr(), bitmap: null_mut() }];
            let mut results = vec![Bytes { first: 7, rest: 7 }; self.texts.len()];
            let ranges = [vec![range(&self.memory), range(&self.texts), range(&results), range(&work), range(&memory), range(&stack)], function.memory()].concat();
            let (mut start, mut left_out) = (0, vec![]);
            while start < self.texts.len() {
                let arguments = [self.texts[start..].as_ptr() as u64, (self.texts.len() - start) as u64, results[start..].as_mut_ptr() as u64, work.as_mut_ptr() as u64];
                let left = if interpreted {
                    unsafe { code.interpret(&arguments, &ranges) as usize }
                } else {
                    let run = unsafe { kernel.function::<unsafe extern "C" fn(u64, u64, u64, u64) -> usize>() };
                    unsafe { run(arguments[0], arguments[1], arguments[2], arguments[3]) }
                };
                start = self.texts.len() - left;
                if left > 0 {
                    left_out.push(start);
                    start += 1;
                }
            }
            assert!(work[0].strings as usize <= range(&memory).end);
            let reader = Reader { memory: vec![range(&self.memory[..self.memory.len() - TEXT_SLACK]), range(&memory)] };
            let read = |result: &Bytes| {
                let entries = if let [_] = functions { [result.first.to_le_bytes(), result.rest.to_le_bytes()].concat() } else { reader.bytes(*result).to_vec() };
                assert_eq!(entries.len(), functions.len() * width);
                functions.iter().zip(entries.as_chunks::<16>().0).map(|(function, entry)| reader.found(function, text(entry))).collect()
            };
            results.iter().enumerate().map(|(row, result)| (!left_out.contains(&row)).then(|| read(result))).collect::<Vec<_>>()
        };
        let compiled = run(false);
        if interpreted {
            assert_eq!(compiled, run(true), "{functions:?} of {}", String::from_utf8_lossy(&self.memory));
        }
        compiled
    }
}

/// Whether an object or an array ends somewhere in this text. If a backslash isn't in a string, which is never valid, it can end anywhere, because kernels don't see a quote after any backslash.
fn has_end(text: &[u8]) -> bool {
    let (mut depth, mut in_string, mut is_escaped) = (0, false, false);
    for byte in text {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' if in_string => is_escaped = true,
            b'\\' => return true,
            b'"' => in_string = !in_string,
            b'{' | b'[' if !in_string => depth += 1,
            b'}' | b']' if !in_string => depth -= 1,
            _ => {}
        }
        if depth == 0 && !in_string {
            return true;
        }
    }
    false
}

/// Whether there's something else where a value should be, so that it isn't there, although the text goes on.
fn lacks_a_value(text: &[u8]) -> bool {
    let (mut before, mut in_string, mut is_escaped) = (b' ', false, false);
    for &byte in text.iter().filter(|byte| **byte > b' ') {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' if in_string => is_escaped = true,
            b'"' => in_string = !in_string,
            _ if in_string || matches!(byte, b'{' | b'[' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n') || before == b'[' && byte == b']' => {}
            _ if matches!(before, b'[' | b',' | b':') => return true,
            _ => {}
        }
        before = byte;
    }
    false
}

/// The same values right in the lines of a file, with other fields after them, and also in lines that are broken.
#[test]
fn values_in_lines() {
    let mut random = Random(7);
    let (mut found, mut left_out, mut broken) = (0, 0, 0);
    for round in 0..2500 {
        let (is_damaged, escapes) = (round % 3 == 0, round % 4 == 0);
        let nodes: Vec<Node> = (0..1 + random.below(20)).map(|_| node(random.pick(&[1, 2, 3, 5]), escapes, &mut random)).collect();
        // Line breaks in strings are escaped.
        let values: Vec<Option<Vec<u8>>> = nodes.iter().map(|node| (random.below(10) > 0).then(|| node.text.replace('\n', " ").into_bytes())).collect();
        let mut line = |value: &Vec<u8>| {
            let after = random.pick(&["}", ",\"b\":5}", " , \"a\" : [1, {\"key\": 2}]}", "}  ", "\t}\r", ", \"key\": \"a { \\\" string\"}"]);
            let line = [value, after.as_bytes()].concat();
            if is_damaged { damage(&line, &mut random).into_iter().map(|byte| if byte == b'\n' { b' ' } else { byte }).collect() } else { line }
        };
        let lines: Vec<Option<Vec<u8>>> = values.iter().map(|value| value.as_ref().map(&mut line)).collect();
        let count = random.pick(&[1, 1, 2, 5]);
        let functions: Vec<JsonFunction> = (0..count).map(|_| JsonFunction { path: some_path(&nodes, &mut random).into(), form: random.pick(&FORMS) }).collect();
        let results = InLines::new(&lines, &mut random).find(&functions, round % 5 == 0);
        for (((node, value), line), result) in nodes.iter().zip(&values).zip(&lines).zip(&results) {
            let (Some(value), Some(line)) = (value, line) else {
                assert_eq!(*result, Some(vec![Found::Nothing; count]));
                continue;
            };
            if is_damaged {
                // If it says that something isn't there, it has seen the end.
                let is_nothing = |result: &Vec<Found>| functions.iter().zip(result).any(|(function, found)| !function.path.is_empty() && *found == Found::Nothing);
                if matches!(line.first(), Some(b'{' | b'[')) && !has_end(line) && !lacks_a_value(line) && functions.iter().all(|function| function.path.len() == 1 && matches!(function.form, Form::Json | Form::Kind)) {
                    broken += 1;
                    let steps = |step: fn(&Step) -> bool| functions.iter().all(|function| step(&function.path[0]));
                    let is_object = line[0] == b'{';
                    if is_object && steps(|step| matches!(step, Step::Key(_))) || !is_object && steps(|step| matches!(step, Step::Position(_))) {
                        assert!(result.as_ref().is_none_or(|result| !is_nothing(result)), "{functions:?} of {}: {result:?}", String::from_utf8_lossy(line));
                    }
                }
                continue;
            }
            let Some(result) = result else {
                // The same reasons as for whole texts.
                let is_unusual = |function: &JsonFunction| is_unusual(function.form) || function.path.iter().any(|step| matches!(step, Step::Key(key) if key.contains('/')));
                let shown = String::from_utf8_lossy(line);
                assert!(shown.contains("\\u") || functions.iter().any(is_unusual), "{functions:?} of {shown}");
                left_out += 1;
                continue;
            };
            for (function, result) in functions.iter().zip(result) {
                let mut node = Some(node);
                let is_ambiguous = function.path.iter().any(|step| {
                    let is_ambiguous = node.is_some_and(|node| node.is_ambiguous(step));
                    node = node.and_then(|node| node.get(step));
                    is_ambiguous
                });
                if !is_ambiguous {
                    let simple = function.apply(value);
                    found += (simple != Found::Nothing) as usize;
                    assert_eq!(*result, simple, "{function:?} of {}", String::from_utf8_lossy(line));
                }
            }
        }
    }
    assert!(found > 1000 && left_out > 100 && broken > 0, "{found}, {left_out} and {broken}");
}

/// Long arrays and objects, where most of a block doesn't matter, and all lengths of keys.
#[test]
fn large_values() {
    let mut random = Random(2);
    for round in 0..60 {
        let count = 1 + random.below(300);
        let flat = random.below(2) == 0;
        let values: Vec<String> = (0..count).map(|i| if flat || random.below(3) > 0 { i.to_string() } else { format!("[{i}, {{\"key\": [{i}]}}]") }).collect();
        let array = format!("[{}]", values.join(random.pick(&[",", ", "]))).into_bytes();
        for at in [0, 1, -1, count as i64 - 1, count as i64, -(count as i64), -(count as i64) - 1, random.below(count) as i64, -(random.below(count) as i64) - 1] {
            let compiled = Compiled::new(TextFunction::Json(JsonFunction { path: [Step::Position(at)].into(), form: Form::Json }));
            let (results, left_out) = compiled.found(std::slice::from_ref(&array), round % 10 == 0, &mut random);
            let expected = usize::try_from(if at < 0 { at + count as i64 } else { at }).ok().and_then(|at| values.get(at));
            let expected = expected.map_or(Found::Nothing, |value| Found::Text(value.clone().into_bytes()));
            assert_eq!((&results[0][0], left_out), (&expected, 0), "at {at} of {count}");
        }
        let key: String = (0..random.below(150)).map(|_| random.pick(&['a', 'b', 'é', '"'])).collect();
        let others: Vec<String> = (0..random.below(40)).map(|i| format!("{}: {{\"b\": {i}, {}: 1}}", string(&format!("{key}{i}"), false, &mut random), string(&key, false, &mut random))).collect();
        let last = format!("{}: 7", string(&key, false, &mut random));
        let object = format!("{{{}}}", others.iter().chain([&last]).cloned().collect::<Vec<_>>().join(",")).into_bytes();
        let compiled = Compiled::new(TextFunction::Json(JsonFunction { path: [Step::Key(key.as_str().into())].into(), form: Form::Json }));
        assert_eq!(compiled.found(&[object], round % 10 == 0, &mut random).0[0], [Found::Text(b"7".into())], "{key}");
    }
}

/// Changes something somewhere.
fn damage(text: &[u8], random: &mut Random) -> Vec<u8> {
    let mut text = text.to_vec();
    for _ in 0..1 + random.below(3) {
        let at = random.below(text.len() + 1);
        match random.below(6) {
            0 | 1 => text.truncate(at),
            2 if at < text.len() => _ = text.remove(at),
            _ => {
                let parts: [&[u8]; 20] = [b"\"", b"\\", b"{", b"}", b"[", b"]", b",", b":", b" ", b"0", b"-", b".", b"e", b"\\u", b"\\ud83d", b"\n", b"\0", b"null", b"\xff", b"true"];
                let part = random.pick(&parts);
                text.splice(at..at, part.iter().copied());
            }
        }
    }
    text
}

const FORMS: [Form; 13] = [
    Form::Json, Form::Text, Form::Whole, Form::Cast(Type::Float64), Form::Cast(Type::Int32), Form::Cast(Type::Boolean), Form::Cast(Type::Timestamp),
    Form::Cast(Type::Decimal { digits: 18, scale: 3 }), Form::Length, Form::Kind, Form::PlainKind, Form::Is(Shape::Array), Form::Is(Shape::Either),
];

/// Texts that aren't valid. What comes out doesn't matter, but nothing else can be read or written.
#[test]
fn broken_texts() {
    let mut random = Random(3);
    for round in 0..1500 {
        let nodes: Vec<Node> = (0..1 + random.below(12)).map(|_| node(random.pick(&[1, 2, 3]), true, &mut random)).collect();
        let strings: Vec<Vec<u8>> = nodes.iter().map(|node| damage(node.text.as_bytes(), &mut random)).collect();
        let function = JsonFunction { path: some_path(&nodes, &mut random).into(), form: random.pick(&FORMS) };
        Compiled::new(TextFunction::Json(function.clone())).found(&strings, round % 2 == 0, &mut random);
        let other = JsonFunction { path: some_path(&nodes, &mut random).into(), form: random.pick(&FORMS) };
        let list = JsonFunction { path: several(&nodes, &mut random).into(), form: random.pick(&[Form::Json, Form::Text]) };
        let keys = JsonFunction { form: Form::Keys(Shape::Object), ..other.clone() };
        for function in [list, keys] {
            Compiled::new(TextFunction::Json(function)).found(&strings, round % 2 == 0, &mut random);
        }
        let last = JsonFunction { path: function.path.iter().take(1).chain(&*other.path).cloned().collect(), form: random.pick(&FORMS) };
        Compiled::new(TextFunction::JsonRecord(JsonRecord { functions: [function, other, last].into() })).found(&strings, round % 2 == 0, &mut random);
    }
    // Without any structure at all.
    for _ in 0..500 {
        let any = |random: &mut Random| (0..random.below(200)).map(|_| random.pick(b"{{[[]}\"\"\"\\:,, u0a1\n")).collect();
        let strings: Vec<Vec<u8>> = (0..10).map(|_| any(&mut random)).collect();
        let step = |random: &mut Random| if random.below(2) == 0 { Step::Key(random.pick(&["a", "u0", "", "1"]).into()) } else { Step::Position(random.below(5) as i64 - 2) };
        let steps: Vec<Step> = (0..random.below(4)).map(|_| step(&mut random)).collect();
        let function = JsonFunction { path: steps.into(), form: random.pick(&FORMS) };
        let list = JsonFunction { path: [&function.path[..], &[Step::Values(random.pick(&[Shape::Array, Shape::Object, Shape::Either]))]].concat().into(), form: random.pick(&[Form::Json, Form::Text]) };
        for function in [function, list] {
            Compiled::new(TextFunction::Json(function)).found(&strings, true, &mut random);
        }
        Compiled::new(TextFunction::Parse { ty: Type::Json, explains: true }).run(&strings, true, &mut random, |_, result| result.rest == 0);
    }
}

unsafe extern "C" {
    fn mmap(address: *mut c_void, len: usize, protection: i32, flags: i32, file: i32, offset: i64) -> *mut c_void;
    fn mprotect(address: *mut c_void, len: usize, protection: i32) -> i32;
}

/// The same as machine code, with texts right before memory that can't be read, apart from the bytes that have to be there.
#[test]
fn texts_at_the_end_of_memory() {
    const PAGE: usize = 1 << 16;
    const PRIVATE_ANONYMOUS: i32 = if cfg!(target_os = "macos") { 0x1002 } else { 0x22 };
    let memory = unsafe { mmap(null_mut(), 2 * PAGE, 3, PRIVATE_ANONYMOUS, -1, 0) }.cast::<u8>();
    assert_eq!(unsafe { mprotect(memory.add(PAGE).cast(), PAGE, 0) }, 0);
    let bytes = unsafe { std::slice::from_raw_parts_mut(memory, PAGE) };
    let mut random = Random(4);
    for _ in 0..150 {
        let root = node(3, true, &mut random);
        let steps = some_path(std::slice::from_ref(&root), &mut random);
        let functions = FORMS.map(|form| JsonFunction { path: steps.clone().into(), form });
        let record = TextFunction::JsonRecord(JsonRecord { functions: functions.clone().into() });
        let several = several(std::slice::from_ref(&root), &mut random);
        let lists = [Form::Json, Form::Text].map(|form| JsonFunction { path: several.clone().into(), form }).into_iter().chain([JsonFunction { path: steps.clone().into(), form: Form::Keys(Shape::Object) }]);
        for function in functions.into_iter().chain(lists).map(TextFunction::Json).chain([record, TextFunction::Parse { ty: Type::Json, explains: true }]) {
            let compiled = Compiled::new(function);
            for i in 0..20 {
                let text = if i == 0 { root.text.clone().into_bytes() } else { damage(root.text.as_bytes(), &mut random) };
                let after = random.pick(&[&b"\""[..], b"}", b"\\", b" ", b"{", b"a", b"7", b","]);
                let start = PAGE - TEXT_SLACK - text.len();
                bytes[start..][..text.len()].copy_from_slice(&text);
                bytes[PAGE - TEXT_SLACK..].fill(after[0]);
                // Longer than what's in the view itself, so that it has an address.
                let views = [Bytes::new(&bytes[start..][..text.len()]); 5];
                let size = compiled.function.work_size([text.len()].into_iter());
                let (mut new, mut stack) = (vec![0u8; size.strings], vec![0u8; size.stack]);
                let mut work = TextWork { strings: new.as_mut_ptr(), stack: stack.as_mut_ptr(), bitmap: null_mut() };
                let mut results = [Bytes::default(); 1];
                unsafe { run_text(&compiled.function, compiled.kernel.function::<TextFn>(), || unreachable!("there's no other kernel"), &views[..1], results.as_mut_ptr().cast(), &mut work) };
            }
        }
    }
}

/// Casts of text, which have to find everything that isn't valid.
#[test]
fn checks() {
    let mut random = Random(5);
    let compiled = Compiled::new(TextFunction::Parse { ty: Type::Json, explains: true });
    let (mut valid, mut invalid) = (0, 0);
    for round in 0..1500 {
        let nodes: Vec<Node> = (0..1 + random.below(30)).map(|_| node(random.pick(&[0, 1, 3, 5]), true, &mut random)).collect();
        let is_damaged = round % 2 == 0;
        let text = |node: &Node, random: &mut Random| if is_damaged { damage(node.text.as_bytes(), random) } else { format!("{}{}{}", space(random), node.text, space(random)).into_bytes() };
        let strings: Vec<Vec<u8>> = nodes.iter().map(|node| text(node, &mut random)).collect();
        let (results, left_out) = compiled.run(&strings, round % 5 == 0, &mut random, |_, result| result.rest == 0);
        assert!(is_damaged || left_out == 0, "the kernel can do all texts that are valid");
        for (string, result) in strings.iter().zip(results) {
            let shown = String::from_utf8_lossy(string);
            assert_eq!(result, is_valid(string), "{shown}");
            assert!(is_damaged || result, "{shown}");
            (valid, invalid) = (valid + result as usize, invalid + !result as usize);
        }
    }
    assert!(valid > 5000 && invalid > 5000, "{valid} and {invalid}");
    // Up to 64 brackets have a bit each.
    let deep = |count: usize| [vec![b'['; count], vec![b']'; count]].concat();
    let (results, left_out) = compiled.run(&[deep(1), deep(63), deep(64), deep(65), deep(5000)], true, &mut random, |_, result| result.rest == 0);
    assert_eq!((results, left_out), (vec![true; 5], 2));
}

#[test]
fn paths_are_steps() {
    assert_eq!(path("$.a[1]").unwrap(), [Step::Key("a".into()), Step::Position(1)]);
}
