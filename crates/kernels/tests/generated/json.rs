//! Compares the kernels that only JSON needs with simple versions.

use backend::{Kernel, Pool};
use extension::Bytes;
use kernels::generate::lines::{ConvertFn, Converter, Fields, LINES_SLACK, NullsFn, ends, json::{BlockMarks, Brackets, BracketsFn, EscapedTexts, JsonFindFn, JsonLines, JsonSearch, Key, UnescapeFn, brackets, nulls, unescape}};
use std::{collections::HashMap, ops::Range, ptr::null};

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

fn range<T>(of: &[T]) -> Range<usize> {
    of.as_ptr() as usize..of.as_ptr() as usize + size_of_val(of)
}

/// Whole lines, and something after them that could be mistaken for a part of the last one.
fn with_slack(lines: &[u8], random: &mut Random) -> Vec<u8> {
    let after = random.pick(&[&b"\"id\":1,"[..], b"}", b"]", b"\"", b"\\", b"\n", b" ", b"{\"id\":"]);
    let mut bytes: Vec<u8> = lines.iter().chain(after.iter().cycle().take(LINES_SLACK)).copied().collect();
    // The interpreter only notices reads outside of it if this isn't followed by other known memory.
    bytes.shrink_to_fit();
    bytes
}

/// Where each value of a valid object starts, by its key as it's written in the file. If one comes twice, the first one counts.
fn values(line: &[u8]) -> HashMap<Vec<u8>, usize> {
    let (mut found, mut depth, mut at) = (HashMap::new(), 0, 0);
    while at < line.len() {
        match line[at] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            b'"' => {
                let start = at + 1;
                at = start;
                while line[at] != b'"' {
                    at += 1 + (line[at] == b'\\') as usize;
                }
                let after = |from: usize| from + line[from..].iter().position(|byte| !byte.is_ascii_whitespace()).unwrap();
                let colon = after(at + 1);
                if depth == 1 && line[colon] == b':' {
                    found.entry(line[start..at].to_vec()).or_insert(after(colon + 1));
                }
            }
            _ => {}
        }
        at += 1;
    }
    found
}

/// Where lines start, the places of all fields in each of them, and which ones are unusual. Those have no places.
#[derive(Debug, PartialEq)]
struct Found {
    starts: Vec<u32>,
    places: Vec<Vec<u32>>,
    string_ends: Vec<Vec<u32>>,
    unusual: Vec<usize>,
}

/// The place of missing fields. Any number is fine that isn't another place.
const NOWHERE: u32 = 3_000_000_000;

/// Runs a kernel over some lines. `rows` are the starts of the ones to look at, or `None` for all of them. `most` is how many rows
/// each call gets.
fn find(search: &JsonSearch, fields: usize, lines: &[u8], rows: Option<&[u32]>, most: usize, interpreted: bool) -> Found {
    let code = search.finder(rows.is_some()).generate();
    let kernel = Kernel::new(&code.allocate(Pool::ALL));
    let len = lines.len() - LINES_SLACK;
    let line_end = |at: usize| at + lines[at..].iter().position(|byte| *byte == b'\n').unwrap() + 1;
    let count = rows.map_or(lines[..len].iter().filter(|byte| **byte == b'\n').count(), |rows| rows.len());
    let mut found = Found { starts: rows.map_or(vec![0; count], |rows| rows.to_vec()), places: vec![vec![NOWHERE; count]; fields], string_ends: vec![vec![0; count]; fields], unusual: vec![] };
    let numbers: Vec<u32> = (0..count as u32).collect();
    let [places, string_ends] = [&mut found.places, &mut found.string_ends].map(|all| all.iter_mut().map(|numbers| numbers.as_mut_ptr()).collect::<Vec<*mut u32>>());
    let start = lines.as_ptr();
    let mut state = JsonLines {
        start, end: unsafe { start.add(len) }, at: start, row: 0, most: 0, starts: found.starts.as_mut_ptr(), rows: numbers.as_ptr(), places: places.as_ptr(),
        nowhere: NOWHERE as usize, string_ends: string_ends.as_ptr(), search: search.as_ptr(),
    };
    while state.row < count {
        state.most = count.min(state.row + most);
        let is_unusual = if interpreted {
            let mut memory = vec![range(lines), search.memory(), range(&found.starts), range(&numbers), range(&places), range(&string_ends), range(std::slice::from_ref(&state))];
            memory.extend(found.places.iter().chain(&found.string_ends).map(|numbers| range(numbers)));
            unsafe { code.interpret(&[&raw mut state as u64], &memory) }
        } else {
            unsafe { kernel.function::<JsonFindFn>()(&mut state) }
        };
        if is_unusual == 1 {
            found.unusual.push(state.row);
            found.places.iter_mut().for_each(|places| places[state.row] = NOWHERE);
            found.string_ends.iter_mut().for_each(|ends| ends[state.row] = 0);
            if rows.is_none() {
                let at = unsafe { state.at.offset_from(start) } as usize;
                found.starts[state.row] = at as u32;
                state.at = unsafe { start.add(line_end(at)) };
            }
            state.row += 1;
        } else if state.row < state.most {
            // The others are empty.
            assert!(rows.is_none() && state.at == state.end);
            break;
        }
    }
    assert!(rows.is_some() || state.at == state.end);
    let done = state.row;
    found.starts.truncate(done);
    found.places.iter_mut().chain(&mut found.string_ends).for_each(|numbers| numbers.truncate(done));
    found
}

const KEYS: [&str; 18] = ["id", "i", "", "user_id", "user", "user_name", "a key with spaces", "é", "[", "x: {", ": ", ",", "a_very_long_key_that_takes_several_vectors", "n1", "n2", "n10", "0", "q\\\""];

fn space(random: &mut Random) -> &'static str {
    random.pick(&["", "", "", "", " ", "  ", "\t"])
}

/// Text of a string, with everything that looks like something else.
fn text(random: &mut Random) -> String {
    let words = ["a", "text", " ", ", ", "[", "]", "{", "}", "\\\"", "\\\\", "\\n", ":", ": ", "\\\"id\\\": 5", "\\\"id\\\": {", "\\\\\\\"id\\\\\\\":[", "id", "é", "\\u00e9", "x: {", "],"];
    let most = random.pick(&[1, 3, 8, 60]);
    (0..random.below(most)).map(|_| random.pick(&words)).collect()
}

fn value(depth: usize, random: &mut Random) -> String {
    match random.below(if depth == 0 { 6 } else { 9 }) {
        0 => random.pick(&["true", "false", "null", "-1.5e3"]).into(),
        1 | 2 => (random.next() >> random.below(64)).to_string(),
        3 => format!("\"{}\"", random.pick(&KEYS)),
        4 | 5 => format!("\"{}\"", text(random)),
        6 => {
            let values: Vec<String> = (0..random.below(5)).map(|_| space(random).to_string() + &value(depth - 1, random) + space(random)).collect();
            format!("[{}]", values.join(","))
        }
        _ => object(depth - 1, &KEYS.map(String::from), random),
    }
}

fn object(depth: usize, keys: &[String], random: &mut Random) -> String {
    let fields: Vec<String> = keys
        .iter()
        .filter_map(|key| (random.below(8) > 0).then(|| format!("{}\"{key}\"{}:{}{}{}", space(random), space(random), space(random), value(depth, random), space(random))))
        .collect();
    format!("{{{}}}", if fields.is_empty() { space(random).into() } else { fields.join(",") })
}

#[test]
fn finds_keys() {
    let random = &mut Random(1);
    let (mut lines_found, mut unusual) = (0, 0);
    for round in 0..400 {
        // Most lines have the same keys in the same order.
        let mut keys: Vec<String> = KEYS.iter().filter(|_| random.below(3) > 0).map(|key| key.to_string()).collect();
        keys.extend((0..random.pick(&[0, 0, 40])).map(|i| format!("field_{i}")));
        let lines: Vec<String> = (0..random.below(60) + 1)
            .map(|_| {
                let mut keys = keys.clone();
                if random.below(5) == 0 && !keys.is_empty() {
                    let (a, b) = (random.below(keys.len()), random.below(keys.len()));
                    keys.swap(a, b);
                    keys.push(keys[a].clone());
                }
                space(random).to_string() + &object(random.below(4), &keys, random) + random.pick(&["\n", "\n", " \n", "\r\n"])
            })
            .collect();
        let (mut file, mut starts) = (String::new(), vec![]);
        for line in &lines {
            file += random.pick(&["", "", "", "", "\n", " \r\n\n"]);
            starts.push(file.len() as u32);
            file += line;
        }
        let file = with_slack((file + random.pick(&["", "", "\n", " \n"])).as_bytes(), random);
        let mut needed: Vec<String> = keys.iter().filter(|_| random.below(3) == 0).cloned().collect();
        needed.extend(random.pick(&[None, None, Some("missing".to_string())]));
        let most = random.pick(&[1, 2, 5, 10, 100]);
        needed.truncate(most);
        // Any order of the places.
        let has_long = random.below(3) == 0;
        let fields = needed.iter().enumerate().map(|(i, key)| Key { name: key.as_bytes(), number: needed.len() - 1 - i, is_long: has_long && random.below(2) == 0 });
        let fields: Vec<Key> = fields.collect();
        let samples = [&file[..file.len() / 2], b"", b"\"id\": 5 \"user_id\", \"user\"          -                    -                      -              "];
        let expected: Vec<HashMap<Vec<u8>, usize>> = lines.iter().map(|line| values(line.as_bytes())).collect();
        for sample in samples {
            let search = JsonSearch::new(&fields, sample).unwrap();
            let most = random.pick(&[1, 2, 7, 1000]);
            let interpreted = round < 100 && sample.len() == samples[round % 3].len();
            for rows in [None, Some((0..lines.len()).filter(|_| random.below(3) == 0).map(|row| starts[row]).collect::<Vec<u32>>())] {
                if rows.is_some() && fields.is_empty() {
                    continue;
                }
                let found = find(&search, fields.len(), &file, rows.as_deref(), most, false);
                if interpreted {
                    assert_eq!(found, find(&search, fields.len(), &file, rows.as_deref(), most, true));
                }
                assert!(rows.is_some() || found.starts == starts);
                for (i, start) in found.starts.iter().enumerate() {
                    let row = starts.binary_search(start).unwrap();
                    lines_found += 1;
                    if found.unusual.contains(&i) {
                        // A missing key could be written in another way.
                        let is_missing = needed.iter().any(|key| !expected[row].contains_key(key.as_bytes()));
                        let is_simple = needed.iter().all(|key| key.is_ascii() && !key.contains('\\'));
                        assert!(is_missing && lines[row].contains(if is_simple { "u00" } else { "\\" }), "{needed:?} in {}", lines[row]);
                        unusual += 1;
                        continue;
                    }
                    let last = fields.iter().map(|key| found.places[key.number][i]).max();
                    let has_all = fields.iter().all(|key| found.places[key.number][i] != NOWHERE);
                    for (key, name) in fields.iter().zip(&needed) {
                        let place = expected[row].get(key.name).map_or(NOWHERE, |place| start + *place as u32);
                        assert_eq!(found.places[key.number][i], place, "{name:?} in {}", lines[row]);
                        let mut end = 0;
                        if key.is_long && place != NOWHERE && file[place as usize] == b'"' && !(has_all && Some(place) == last) {
                            let inside = &file[place as usize + 1..];
                            let len = inside.iter().position(|byte| b"\"\\".contains(byte)).unwrap();
                            end = if inside[len] == b'"' { place + 1 + len as u32 } else { 1 };
                        }
                        assert_eq!(found.string_ends[key.number][i], end, "{name:?} in {}", lines[row]);
                    }
                }
            }
        }
    }
    println!("{unusual} of {lines_found} lines were unusual");
}

/// Whatever is in a line, the result is the same with any probes, and doesn't depend on the lines around it.
#[test]
fn any_lines() {
    let random = &mut Random(2);
    let words = ["{", "}", "[", "]", "\"", "\\", ":", ",", " ", "\"id\"", "\"user\"", "\"id\":", "\"user\": ", "{\"id\":1,", "\\\"", "\\u00", "1", "\n", "\n{", "\r", "é", "\0"];
    let mut found_some = 0;
    for round in 0..5000 {
        let most = random.pick(&[3, 20, 150]);
        let text: String = (0..random.below(most)).map(|_| random.pick(&words)).collect::<String>() + "\n";
        let file = with_slack(text.as_bytes(), random);
        let is_long = random.below(2) == 0;
        let keys = [("user", 1), ("id", 0), ("x\\\"", 2)].map(|(name, number)| Key { name: name.as_bytes(), number, is_long });
        let single = [Key { number: 0, ..keys[0] }];
        let keys = random.pick(&[&keys[..], &keys[..2], &single]);
        let samples = [&file[..], b"", b"\"id\" \"us  \"i:   \"xd\"       \"u\"        -            -              -              -                     "];
        let results = samples.map(|sample| find(&JsonSearch::new(keys, sample).unwrap(), keys.len(), &file, None, 1000, round < 500));
        assert!(results[0] == results[1] && results[1] == results[2], "{text:?}: {results:?}");
        let [found, ..] = results;
        found_some += found.places.iter().flatten().filter(|place| **place != NOWHERE).count();
        let all = |value: u32| vec![vec![value; found.starts.len()]; keys.len()];
        let mut single = Found { starts: found.starts.clone(), places: all(NOWHERE), string_ends: all(0), unusual: vec![] };
        let search = JsonSearch::new(keys, &file).unwrap();
        for (row, start) in found.starts.iter().enumerate() {
            let line = file[*start as usize..].split_inclusive(|byte| *byte == b'\n').next().unwrap();
            let alone = find(&search, keys.len(), &with_slack(line, random), None, 1, false);
            alone.places.iter().zip(&mut single.places).filter(|(from, _)| from[0] != NOWHERE).for_each(|(from, to)| to[row] = from[0] + start);
            alone.string_ends.iter().zip(&mut single.string_ends).for_each(|(from, to)| to[row] = if from[0] > 1 { from[0] + start } else { from[0] });
            single.unusual.extend(alone.unusual.iter().map(|_| row));
        }
        assert_eq!(found, single, "{text:?}");
    }
    println!("{found_some} values");
    assert!(found_some > 100);
}

/// Checks JSON one token after the other.
struct Checker<'a> {
    line: &'a [u8],
    at: usize,
    /// Whether everything in nested values has to be right. Otherwise, it's enough if there's always a comma, a colon or a bracket
    /// between two values, and never two of them without a value.
    is_strict: bool,
}

impl Checker<'_> {
    /// The next byte that isn't a space.
    fn peek(&mut self) -> u8 {
        while b" \t\r".contains(&self.line[self.at]) {
            self.at += 1;
        }
        self.line[self.at]
    }

    fn take(&mut self, wanted: &[u8]) -> Option<u8> {
        let byte = self.peek();
        self.at += 1;
        wanted.contains(&byte).then_some(byte)
    }

    /// Behind the first quote.
    fn string(&mut self) -> Option<()> {
        loop {
            match self.line[self.at] {
                b'"' => break,
                b'\n' => return None,
                b'\\' if self.line[self.at + 1] == b'\n' => return None,
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        Some(())
    }

    fn key(&mut self) -> Option<Range<usize>> {
        self.take(b"\"")?;
        let start = self.at;
        self.string()?;
        let key = start..self.at - 1;
        self.take(b":")?;
        Some(key)
    }

    fn value(&mut self) -> Option<()> {
        match self.peek() {
            b'"' => {
                self.at += 1;
                self.string()
            }
            b'{' | b'[' if !self.is_strict => self.nested(),
            opening @ (b'{' | b'[') => {
                self.at += 1;
                let closing = opening + 2;
                if self.peek() == closing {
                    self.at += 1;
                    return Some(());
                }
                loop {
                    if opening == b'{' {
                        self.key()?;
                    }
                    self.value()?;
                    if self.take(&[b',', closing])? == closing {
                        return Some(());
                    }
                }
            }
            _ => {
                let len = self.line[self.at..].iter().position(|byte| b" \t\r\n\",:[]{}".contains(byte)).unwrap();
                self.at += len;
                (len > 0).then_some(())
            }
        }
    }

    /// A nested value, by the simple rules.
    fn nested(&mut self) -> Option<()> {
        let mut depth = 0;
        let (mut wants_value, mut is_open, mut is_string) = (true, false, false);
        loop {
            match self.peek() {
                b'\n' => return None,
                b'{' | b'[' if wants_value => {
                    (depth, is_open) = (depth + 1, true);
                    self.at += 1;
                }
                b'}' | b']' if !wants_value || is_open => {
                    (depth, wants_value, is_open, is_string) = (depth - 1, false, false, false);
                    self.at += 1;
                }
                b',' if !wants_value => {
                    (wants_value, is_string) = (true, false);
                    self.at += 1;
                }
                b':' if is_string => {
                    (wants_value, is_string) = (true, false);
                    self.at += 1;
                }
                b'{' | b'[' | b'}' | b']' | b',' | b':' => return None,
                byte if wants_value => {
                    self.value()?;
                    (wants_value, is_open, is_string) = (false, false, byte == b'"');
                }
                _ => return None,
            }
            if depth == 0 {
                return Some(());
            }
        }
    }

    /// Where the values of these keys start. Reads the object up to the last one of them, or all of it if one is missing. `None` if
    /// something is wrong there.
    fn find(&mut self, keys: &[Key]) -> Option<Vec<Option<usize>>> {
        let mut places = vec![None; keys.len()];
        self.take(b"{")?;
        let mut is_first = true;
        while places.contains(&None) {
            if is_first && self.peek() == b'}' {
                self.at += 1;
                self.take(b"\n")?;
                break;
            }
            is_first = false;
            let key = self.key()?;
            self.peek();
            if self.line[self.at] == b'\n' {
                return None;
            }
            if let Some(i) = keys.iter().position(|other| *other.name == self.line[key.clone()]) {
                places[i].get_or_insert(self.at);
            }
            if places.contains(&None) {
                self.value()?;
                if self.take(b",}")? == b'}' {
                    self.take(b"\n")?;
                    break;
                }
            }
        }
        Some(places)
    }
}

/// Changes one character that matters, or cuts the line somewhere. Then the next one goes on right there, or after a line break.
fn damage(lines: &str, random: &mut Random) -> String {
    let special: Vec<usize> = lines.bytes().enumerate().filter(|(_, byte)| b"{}[],:\"".contains(byte)).map(|(at, _)| at).collect();
    let at = random.pick(&special);
    let (before, after) = lines.split_at(at);
    match random.below(6) {
        0 => before.to_string() + &after[1..],
        1 => before.to_string() + &after[..1] + after,
        2 | 3 => before.to_string() + random.pick(&["{", "}", "[", "]", ",", ":", "\"", " "]) + &after[1..],
        4 => before.to_string() + "\n",
        _ => {
            // The first line ends anywhere, and the others follow right after it.
            let (first, others) = lines.split_once('\n').unwrap();
            let mut end = random.below(first.len() + 1);
            while !first.is_char_boundary(end) {
                end -= 1;
            }
            first[..end].to_string() + others
        }
    }
}

/// Whatever is wrong with a line, the kernel notices it if it's before the last key that's needed.
#[test]
fn broken_lines() {
    let random = &mut Random(9);
    let names = ["a", "id", "user", "tags", "text", "n1", "n2", "x: {"].map(String::from);
    let (mut broken, mut missed, mut fine) = (0, 0, 0);
    for round in 0..20_000 {
        let depth = random.below(4);
        let lines: String = (0..3).map(|_| space(random).to_string() + &object(depth, &names, random) + "\n").collect();
        let lines = damage(&lines, random);
        let is_long = random.below(4) == 0;
        let keys: Vec<Key> = names.iter().filter(|_| random.below(4) == 0).map(|name| Key { name: name.as_bytes(), number: 0, is_long }).collect();
        let keys: Vec<Key> = keys.into_iter().enumerate().map(|(number, key)| Key { number, ..key }).collect();
        if keys.is_empty() {
            continue;
        }
        let file = with_slack(lines.as_bytes(), random);
        let sample = if random.below(2) == 0 { &file[..] } else { b"" };
        let found = find(&JsonSearch::new(&keys, sample).unwrap(), keys.len(), &file, None, random.pick(&[1, 1000]), round < 1000);
        let all: Vec<&str> = lines.split_inclusive('\n').filter(|line| !line.trim().is_empty()).collect();
        assert_eq!(found.starts.len(), all.len(), "{lines:?}");
        for (row, line) in all.iter().enumerate() {
            let check = |is_strict| Checker { line: line.as_bytes(), at: 0, is_strict }.find(&keys);
            let is_unusual = found.unusual.contains(&row);
            match (check(true), check(false)) {
                (Some(places), _) => {
                    fine += 1;
                    // A missing key could be written in another way.
                    if is_unusual && places.contains(&None) && line.contains("u00") {
                        continue;
                    }
                    assert!(!is_unusual, "this is fine: {line:?}");
                    let start = found.starts[row];
                    let actual: Vec<Option<usize>> = found.places.iter().map(|places| (places[row] != NOWHERE).then(|| (places[row] - start) as usize)).collect();
                    assert_eq!(actual, places, "{line:?}");
                }
                (None, Some(_)) => missed += !is_unusual as usize,
                (None, None) => {
                    broken += 1;
                    assert!(is_unusual, "this is broken before the last of {:?}: {line:?}", keys.iter().map(|key| str::from_utf8(key.name).unwrap()).collect::<Vec<_>>());
                }
            }
        }
    }
    println!("{broken} lines are broken, {fine} are fine, and in {missed} others only the kind of a bracket or comma is wrong");
    assert!(broken > 5000);
}

/// The search for the end of a long string stops at the end of its line.
#[test]
fn long_strings_without_an_end() {
    let random = &mut Random(7);
    let keys = [Key { name: b"text", number: 0, is_long: true }, Key { name: b"id", number: 1, is_long: false }];
    let search = JsonSearch::new(&keys, b"").unwrap();
    for len in 0..200 {
        for start in ["", "\\n"] {
            let first = format!("{{\"text\": \"{start}{}\n", "x".repeat(len));
            let file = with_slack((first.clone() + "{\"id\": 7, \"text\": \"\"}\n").as_bytes(), random);
            let found = find(&search, 2, &file, None, 1000, true);
            let next = first.len() as u32;
            assert_eq!((found.starts, found.unusual), (vec![0, next], vec![0]));
            assert_eq!(found.places, [[NOWHERE, next + 18], [NOWHERE, next + 7]]);
        }
    }
}

/// A text can have an escaped character anywhere, and end anywhere after that. Blocks have 64 bytes, so this covers all distances from
/// where one ends.
#[test]
fn escapes_in_long_texts() {
    let random = &mut Random(10);
    for escape in ["\\n", "\\\"", "\\\\"] {
        let (mut file, mut starts, mut places) = (String::new(), vec![], vec![]);
        for before in 64..128 {
            for after in 60..200 {
                starts.push(file.len() as u32);
                file += &format!("{{\"text\":\"{}{escape}{}\",\"id\":", "x".repeat(before), "x".repeat(after));
                places.push(file.len() as u32);
                file += "7}\n";
            }
        }
        for is_long in [false, true] {
            let keys = [Key { name: b"text", number: 0, is_long }, Key { name: b"id", number: 1, is_long: false }];
            for keys in [&keys[..], &[Key { number: 0, ..keys[1] }]] {
                let found = find(&JsonSearch::new(keys, b"").unwrap(), keys.len(), &with_slack(file.as_bytes(), random), None, starts.len(), false);
                assert_eq!((&found.starts, &found.places[keys.len() - 1], found.unusual.len()), (&starts, &places, 0));
            }
        }
    }
}

#[test]
fn long_keys() {
    let new = |len: usize| JsonSearch::new(&[Key { name: "x".repeat(len).as_bytes(), number: 0, is_long: false }], b"");
    assert!(new(94).is_some() && new(95).is_none());
}

/// What can come after a value.
const ENDS: [u8; 256] = ends(b",} \t\r\n", false);

/// What a string stands for, given what comes after its first quote. `None` if it's broken.
fn unescaped(line: &str) -> Option<String> {
    let (mut units, mut rest) = (vec![], line.chars());
    loop {
        let char = match rest.next()? {
            '"' => break,
            '\n' => return None,
            '\\' => match rest.next()? {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'u' => {
                    let digits: String = rest.by_ref().take(4).collect();
                    units.push(u16::from_str_radix(&digits, 16).ok().filter(|_| digits.len() == 4 && !digits.starts_with('+'))?);
                    continue;
                }
                char @ ('"' | '\\' | '/') => char,
                _ => return None,
            },
            char => char,
        };
        units.extend(char.encode_utf16(&mut [0; 2]).iter());
    }
    Some(String::from_utf16_lossy(&units))
}

#[test]
fn escaped_characters() {
    let random = &mut Random(3);
    let codes = [false, true].map(unescape);
    let kernels = codes.each_ref().map(|code| Kernel::new(&code.allocate(Pool::ALL)));
    let common = ["\\n", "\\\"", "\\\\", "\\/", "\\t", "\\r", "\\b", "\\f", "\\u0041", "\\u00e9", "\\u20AC", "\\uffff", "\\ud83d\\ude00", "\\u007f\\u0080", "\\u07ff\\u0800", "\\u0000", "é", "😀", "abc", "a text", " ", "\\\"id\\\":", "\\\\\\\\"];
    let rare = ["\\ud83d", "\\ude00", "\\ud83d\\ud83d\\ude00", "\\udbff\\udfff", "\\ud800\\n", "\\ud7ff\\ue000", "\\ud83d\\u0041", "\\ud83d\\n", "\\ud83dde00"];
    let broken = ["\\x", "\\u12", "\\u123g", "\\u+123", "\\ud83d\\u12", "\n", "\\\n", "\\\u{0}", "\\é"];
    let (mut rows_seen, mut rows_left) = (0, 0);
    for round in 0..1600 {
        let (code, kernel) = (&codes[round % 2], &kernels[round % 2]);
        let parts = random.pick(&[1, 5, 30, 200]);
        let other: Option<String> = random.pick(&[None, Some("null\n".into()), Some("5\"\n".into())]);
        let (between, is_dense) = ("x".repeat(random.below(70)), random.below(2) == 0);
        let lines: Vec<String> = (0..random.below(40) + 1)
            .map(|_| {
                let mut line = String::from("\"");
                for _ in 0..random.below(parts) {
                    let is_rare = random.below(10) == 0;
                    line += random.pick(if is_rare { &rare } else { &common });
                    line += if is_dense { "" } else { &between[..random.below(between.len() + 1)] };
                }
                if random.below(20) == 0 {
                    line += random.pick(&broken);
                }
                line + random.pick(&["\"", "\"", "\"", "\"", "\",\"\\", ""]) + "\n"
            })
            .chain(other)
            .collect();
        let bytes = lines.concat();
        let file = with_slack(bytes.as_bytes(), random);
        let mut places = vec![0];
        lines.iter().for_each(|line| places.push(places.last().unwrap() + line.len() as u32));
        let mut rows: Vec<u32> = (0..lines.len() as u32).filter(|_| random.below(4) > 0).collect();
        if rows.is_empty() {
            rows.push(0);
        }
        // Everything together needs at most as much as before, and some slack.
        let memory = vec![0x55u8; bytes.len() + LINES_SLACK];
        let run = |run: &dyn Fn(*mut EscapedTexts, Vec<Range<usize>>) -> u64| {
            let (mut left, mut memory, mut texts) = (rows.clone(), memory.clone(), vec![Bytes::default(); lines.len()]);
            let to = memory.as_mut_ptr();
            let mut state = EscapedTexts { start: file.as_ptr(), places: places.as_ptr(), ends: &ENDS, rows: left.as_mut_ptr(), to, texts: texts.as_mut_ptr() };
            let mut known = vec![range(&file), range(&places), range(&left), range(&memory), range(&texts), range(std::slice::from_ref(&state)), range(&ENDS), Converter::memory().pop().unwrap()];
            known.extend(kernels::generate::lines::json::memory());
            let count = run(&mut state, known) as usize;
            left.truncate(count);
            assert!(unsafe { state.to.offset_from(to) } as usize <= bytes.len());
            let texts: Vec<Vec<u8>> = texts.iter().map(|text| unsafe { text.bytes() }.to_vec()).collect();
            (left, texts)
        };
        let (left, texts) = run(&|state, _| unsafe { kernel.function::<UnescapeFn>()(state, rows.len()) });
        if round < 160 {
            let slow = run(&|state, known| unsafe { code.interpret(&[state as u64, rows.len() as u64], &known) });
            assert_eq!((&left, &texts), (&slow.0, &slow.1));
        }
        for row in rows {
            let expected = lines[row as usize].strip_prefix('"').and_then(unescaped);
            assert_eq!(expected.is_none(), left.contains(&row), "{:?}", lines[row as usize]);
            assert_eq!(expected.unwrap_or_default().as_bytes(), texts[row as usize], "{:?}", lines[row as usize]);
            rows_seen += 1;
        }
        rows_left += left.len();
    }
    println!("{rows_left} of {rows_seen} rows were left");
}

/// Converts one field per line. Returns the texts, or `None` where a value is unusual.
fn raw_values(lines: &[u8], places: &[u32], interpreted: bool) -> Vec<Option<Vec<u8>>> {
    texts(Converter::JsonRaw, lines, places, &[], interpreted)
}

fn texts(converter: Converter, lines: &[u8], places: &[u32], string_ends: &[u32], interpreted: bool) -> Vec<Option<Vec<u8>>> {
    let code = converter.generate();
    let ends = ENDS;
    let run = |run: &dyn Fn(*const Fields, *mut u8, Vec<Range<usize>>) -> u64| {
        let (mut texts, mut unusual) = (vec![Bytes::default(); places.len()], vec![0u32; places.len() + 1]);
        let start = lines.as_ptr();
        let fields = Fields {
            start, places: places.as_ptr(), ends: &ends, separators: null(), quotes: null(), string_ends: string_ends.as_ptr(), unusual: unusual.as_mut_ptr(),
        };
        let mut memory = vec![range(lines), range(places), range(string_ends), range(&ends), range(&texts), range(&unusual), range(std::slice::from_ref(&fields))];
        memory.extend(Converter::memory());
        let left = run(&fields, texts.as_mut_ptr().cast(), memory) as usize;
        let value = |(row, text): (usize, &Bytes)| (!unusual[..left].contains(&(row as u32))).then(|| unsafe { text.bytes() }.to_vec());
        texts.iter().enumerate().map(value).collect::<Vec<_>>()
    };
    let kernel = Kernel::new(&code.allocate(Pool::ALL));
    let result = run(&|fields, values, _| unsafe { kernel.function::<ConvertFn>()(fields, places.len(), values) });
    if interpreted {
        assert_eq!(result, run(&|fields, values, memory| unsafe { code.interpret(&[fields as u64, places.len() as u64, values as u64], &memory) }));
    }
    result
}

#[test]
fn values_as_they_are() {
    let random = &mut Random(4);
    for round in 0..400 {
        let depth = random.below(6);
        let values: Vec<String> = (0..random.below(30) + 1).map(|_| value(depth, random)).collect();
        let (mut file, mut places) = (String::new(), vec![]);
        for value in &values {
            file += "{\"x\":";
            places.push(file.len() as u32);
            // Values can look like the start of a line as well, but don't come after a line break.
            file += &format!("{value}{}\n", random.pick(&["}", "}", ",\"y\": [\"]}\"]}", " }", "\t,\"y\": 5}"]));
        }
        // A field that's missing has the place of a bracket at the start of a line.
        places.push(random.pick(&file.match_indices("{\"x\":").map(|(at, _)| at as u32).collect::<Vec<_>>()));
        let found = raw_values(&with_slack(file.as_bytes(), random), &places, round < 100);
        for (value, found) in values.iter().zip(&found) {
            let expected = (value != "null").then_some(value.as_str());
            assert_eq!(found.as_deref().map(|found| str::from_utf8(found).unwrap()), expected);
        }
        assert_eq!(found.last(), Some(&None));
    }
}

#[test]
fn long_strings() {
    let random = &mut Random(6);
    for round in 0..200 {
        let (mut file, mut places, mut ends, mut expected) = (String::new(), vec![], vec![], vec![]);
        for _ in 0..random.below(30) + 1 {
            let text = text(random);
            file += "{\"x\":";
            places.push(file.len() as u32);
            let end = if text.contains('\\') { 1 } else { file.len() + 1 + text.len() };
            ends.push(random.pick(&[0, end as u32]));
            file += &random.pick(&[format!("\"{text}\"}}\n"), format!("\"{text}\",\"y\": 5}}\n")]);
            expected.push((!text.contains('\\')).then(|| text.into_bytes()));
        }
        assert_eq!(texts(Converter::JsonLongText, &with_slack(file.as_bytes(), random), &places, &ends, round < 50), expected);
    }
}

/// Without a last bracket or quote, there is no value, and neither if something is missing or doubled. It also doesn't matter what comes
/// in the next line.
#[test]
fn values_without_an_end() {
    let random = &mut Random(5);
    let words = ["{", "}", "[", "]", "\"", "\\", ",", " ", ":", "\\\"", "a", "}]", "],", "},", "null", "\"a\":", "\"b\",", "[1", "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"];
    let (mut found_some, mut nested) = (0, 0);
    for round in 0..20_000 {
        let most = random.pick(&[3, 10, 60]);
        let line = |random: &mut Random| (0..random.below(most)).map(|_| random.pick(&words)).collect::<String>() + "\n";
        let (first, second) = (format!(" {}", line(random)), line(random));
        let alone = raw_values(&with_slack(first.as_bytes(), random), &[1], round < 1000);
        let together = raw_values(&with_slack((first.clone() + &second).as_bytes(), random), &[1], false);
        assert_eq!(alone, together, "{first:?}");
        let mut checker = Checker { line: first.as_bytes(), at: 1, is_strict: false };
        let mut end = || {
            checker.value()?;
            ENDS[checker.line[checker.at] as usize].eq(&1).then_some(checker.at)
        };
        let expected = if first.as_bytes()[1] == b' ' { None } else { end().map(|end| &first[1..end]).filter(|value| !value.starts_with("null")) };
        // Backslashes aren't valid outside of strings. If a quote comes after one, it can go either way.
        if first.contains("\\\"") && alone[0].as_deref() != expected.map(|value| value.as_bytes()) {
            continue;
        }
        assert_eq!(alone[0].as_deref().map(|found| str::from_utf8(found).unwrap()), expected, "{first:?}");
        found_some += expected.is_some() as usize;
        nested += expected.is_some_and(|value| value.len() > 2 && value.starts_with(['{', '['])) as usize;
    }
    println!("{found_some} values, of which {nested} are nested");
    assert!(nested > 100);
}

#[test]
fn nulls_and_missing_fields() {
    let random = &mut Random(8);
    let kernels = [4, 8, 16].map(|width| (width, nulls(width)));
    for round in 0..300 {
        let (mut file, mut places, mut is_null) = (String::from("{"), vec![], vec![]);
        let values = ["null", "null", "missing", "\"null\"", "5", "nullx", "nul", "{}", "[null]"];
        for _ in 0..random.below(200) + 1 {
            let value = random.pick(&values);
            places.push(if value == "missing" { 0 } else { file.len() as u32 });
            is_null.push(["null", "missing"].contains(&value));
            file += &format!("{value}{}", random.pick(&["}\n", ",", " }\n", "\r\n", "\t,"]));
        }
        let (file, rows) = (with_slack((file + "\n").as_bytes(), random), places.len());
        let (width, code) = &kernels[round % 3];
        let left_out: Vec<u32> = (0..rows as u32).filter(|row| is_null[*row as usize] || random.below(2) == 0).collect();
        if left_out.is_empty() {
            continue;
        }
        let run = |run: &dyn Fn([u64; 4], Vec<Range<usize>>) -> u64| {
            let (mut list, mut out, mut valid) = (left_out.clone(), vec![0x55u8; rows * width], vec![u64::MAX; rows.div_ceil(64)]);
            let ends = ends(b"", false);
            let fields = Fields {
                start: file.as_ptr(), places: places.as_ptr(), ends: &ends, separators: null(), quotes: null(), string_ends: null(),
                unusual: list.as_mut_ptr(),
            };
            let memory = vec![range(&file), range(&places), range(&list), range(&out), range(&valid), range(&ends), range(std::slice::from_ref(&fields))];
            let left = run([&raw const fields as u64, left_out.len() as u64, out.as_mut_ptr() as u64, valid.as_mut_ptr() as u64], memory);
            list.truncate(left as usize);
            (list, out, valid)
        };
        let kernel = Kernel::new(&code.allocate(Pool::ALL));
        let results = run(&|[fields, count, out, valid], _| unsafe { kernel.function::<NullsFn>()(fields as _, count as usize, out as _, valid as _) });
        if round < 100 {
            assert_eq!(results, run(&|arguments, memory| unsafe { code.interpret(&arguments, &memory) }));
        }
        let (list, out, valid) = results;
        assert_eq!(list, left_out.iter().copied().filter(|row| !is_null[*row as usize]).collect::<Vec<_>>());
        for row in 0..rows {
            assert_eq!(valid[row / 64] >> (row % 64) & 1 == 0, is_null[row]);
            if is_null[row] {
                assert!(out[row * width..][..*width].iter().all(|byte| *byte == 0));
            }
        }
    }
}

/// What the kernel for brackets should return for some blocks.
fn brackets_of(bytes: &[u8], text: &mut [u8], marks: &mut [BlockMarks], state: &mut Brackets) {
    for (block, bytes) in bytes.chunks(64).enumerate() {
        let mut found = BlockMarks::default();
        for (i, byte) in bytes.iter().enumerate() {
            let bit = 1u64 << i;
            let is_escaped = std::mem::take(&mut state.is_escaped) == 1;
            match byte {
                b'\\' if !is_escaped => state.is_escaped = 1,
                b'"' if !is_escaped => state.in_string = !state.in_string,
                _ => {}
            }
            let in_string = state.in_string != 0;
            found.strings |= if in_string { bit } else { 0 };
            for (wanted, marks, number) in [(b"{[", &mut found.opening, 0), (b"}]", &mut found.closing, 1)] {
                if wanted.contains(byte) {
                    *marks |= bit;
                    state.all[number] += 1;
                    state.outside[number] += !in_string as u64;
                }
            }
            if *byte == b'\n' {
                found.breaks |= bit;
                *if in_string { &mut state.breaks_in } else { &mut state.breaks_outside } |= bit;
            }
            text[block * 64 + i] = if *byte == b'\n' { b' ' } else { *byte };
        }
        marks[block] = found;
    }
}

#[test]
fn marks_of_brackets() {
    let kernel = Kernel::new(&brackets().allocate(Pool::ALL));
    let kernel = unsafe { kernel.function::<BracketsFn>() };
    let mut random = Random(11);
    for round in 0..600 {
        let blocks = 1 + random.below(if round < 500 { 4 } else { 100 });
        let usual = random.pick(&["ab, 1:", "ab, 1:\n[]", "\"{[]}\n", "\\\"a{", "{[]}"]).as_bytes();
        let rare = 1 + random.below(40);
        let bytes: Vec<u8> = (0..blocks * 64).map(|_| if random.below(rare) == 0 { random.pick(b"\"\\{}[]\n;[]|~") } else { random.pick(usual) }).collect();
        let start = Brackets {
            outside: [random.below(9) as u64, 5], all: [1 << 40, 7], bytes: bytes.as_ptr(), text: null::<u8>().cast_mut(), marks: null::<BlockMarks>().cast_mut(),
            in_string: random.pick(&[0, u64::MAX]), is_escaped: random.pick(&[0, 0, 1]), breaks_in: 0, breaks_outside: 0,
        };
        let run = |run: &dyn Fn(&mut Brackets, &mut [u8], &mut [BlockMarks])| {
            let (mut text, mut marks) = (vec![0; bytes.len()], vec![BlockMarks::default(); blocks]);
            let mut state = Brackets { text: text.as_mut_ptr(), marks: marks.as_mut_ptr(), ..start };
            run(&mut state, &mut text, &mut marks);
            (text, marks, state.outside, state.all, state.in_string, state.is_escaped, state.breaks_in != 0, state.breaks_outside != 0)
        };
        let expected = run(&|state, text, marks| brackets_of(&bytes, text, marks, state));
        let found = run(&|state, _, _| unsafe { assert_eq!(kernel(state, blocks), 0) });
        assert_eq!(found, expected, "{:?}", String::from_utf8_lossy(&bytes));
        if round % 5 == 0 {
            let code = brackets();
            let found = run(&|state, text, marks| {
                let known = [range(&bytes), range(text), range(marks), range(std::slice::from_ref(state))];
                unsafe { code.interpret(&[&raw mut *state as u64, blocks as u64], &known) };
            });
            assert_eq!(found, expected, "interpreted: {:?}", String::from_utf8_lossy(&bytes));
        }
    }
}

/// `cargo test --workspace --release --test generated -- json::brackets_speed --ignored --nocapture`, with a file in `FILE`.
#[test]
#[ignore]
fn brackets_speed() {
    let file = std::fs::read(std::env::var("FILE").unwrap()).unwrap();
    let kernel = Kernel::new(&brackets().allocate(Pool::ALL));
    let kernel = unsafe { kernel.function::<BracketsFn>() };
    let (mut text, mut marks) = (vec![0u8; 1 << 20], vec![BlockMarks::default(); 1 << 14]);
    for _ in 0..4 {
        let start = std::time::Instant::now();
        for piece in file.chunks_exact(1 << 20) {
            let mut state = Brackets { outside: [0; 2], all: [0; 2], bytes: piece.as_ptr(), text: text.as_mut_ptr(), marks: marks.as_mut_ptr(), in_string: 0, is_escaped: 0, breaks_in: 0, breaks_outside: 0 };
            unsafe { kernel(&mut state, piece.len() / 64) };
        }
        let time = start.elapsed().as_secs_f64();
        println!("{:.0} ms, {:.1} GB/s", time * 1e3, file.len() as f64 / time / 1e9);
    }
}
