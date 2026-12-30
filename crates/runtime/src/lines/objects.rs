//! JSON files that don't have one object in each line: a large array, objects over several lines, or several of them right after each other.
//!
//! These are changed while they are read, so that they look like all others. After that, nobody has to know about it:
//!
//! ```text
//! file    [⏎··{⏎····"a": 1,⏎····"b": [2]⏎··},⏎··{"a": 3}]
//! lines   ····{·····"a": 1,·····"b": [2]···}⏎···{"a": 3}⏎
//! ```
//!
//! Nothing moves, so an error is still at the same place as in the file. Only if there's nothing at all between two objects, a line break has to be added.
//!
//! Where an object ends depends on how many brackets are open, and which of them are in strings. In the middle of a file, nobody knows that. So this takes two steps:
//!
//! 1. **[`Objects::mark`]** goes through a piece on its own. A kernel marks all brackets and strings, and counts how many brackets are open after it, both if the piece starts
//!    within a string and if it doesn't. That's most of the work.
//! 2. **[`Objects::separate`]** changes what's between objects, once all pieces before it are marked. It only looks at brackets, and skips most of them.
//!
//! Whatever is wrong between two objects stays there, or gets a special byte. So it's in a line that isn't an object, and whoever reads that one notices it, at the right time.

use super::split::{After, Before, STATES, State};
use crate::{kernels, schedule::{BufferPool, Fetched}, storage::FileBytes};
use compiler::{LINES_SLACK, json::{BlockMarks, Brackets}};
use std::sync::Arc;

/// Takes the place of an object's first bracket if there's no comma before it.
pub const NO_COMMA: u8 = 1;
/// The same if it comes after the end of an array.
pub const AFTER_ARRAY: u8 = 2;

const BLOCK: usize = 64;

/// How the start of a piece can be. A file starts outside of strings.
const IN_STRING: u8 = 1;
/// The first byte is escaped.
const ESCAPED: u8 = 2;

/// How far a file is, apart from strings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Nesting {
    /// How many brackets are open. If the file is broken, that can also be less than none.
    pub depth: i64,
    /// The first byte of the file that isn't a space, or 0 if there was none. It says whether the file is an array.
    first: u8,
    /// The last one up to here, and whether there are spaces after it.
    last: u8,
    is_apart: bool,
}

impl Nesting {
    /// How many brackets are open between two objects.
    fn between(self) -> i64 {
        (self.first == b'[') as i64
    }

    /// See [`Format::missing`](super::Format::missing).
    pub fn missing(self) -> Option<(&'static str, bool)> {
        match self.depth - self.between() {
            _ if self.depth <= 0 => None,
            0 => Some(("the file ends before the array is closed", false)),
            _ => Some(("the file ends before this object is closed", true)),
        }
    }
}

/// The first and the last byte in a piece that aren't spaces, and whether there are spaces after that. `None` if there are only spaces.
pub type Seen = Option<(u8, u8, bool)>;

pub fn after(before: Nesting, change: i64, seen: Seen) -> Nesting {
    let depth = before.depth + change;
    match seen {
        None => Nesting { depth, is_apart: true, ..before },
        Some((first, last, is_apart)) => Nesting { depth, first: if before.first == 0 { first } else { before.first }, last, is_apart },
    }
}

fn is_space(byte: &u8) -> bool {
    b" \t\r\n".contains(byte)
}

/// Whether a file needs this, going by its start. If the first line is an object, it doesn't. `None` if there's nothing but spaces.
pub fn are_apart(start: &[u8]) -> Option<bool> {
    let bytes = super::json::without_mark(start);
    let bytes = &bytes[bytes.iter().position(|byte| !is_space(byte))?..];
    if bytes[0] != b'{' {
        return Some(bytes[0] == b'[');
    }
    let (line, others) = bytes.split_at(bytes.iter().position(|byte| *byte == b'\n').unwrap_or(bytes.len()));
    let (mut depth, mut in_string, mut is_escaped, mut key) = (0, false, false, 0);
    for (at, byte) in line.iter().enumerate() {
        match byte {
            _ if std::mem::take(&mut is_escaped) => {}
            b'\\' => is_escaped = true,
            b'"' => {
                in_string = !in_string;
                key = if key == 0 && !in_string { at + 1 } else { key };
            }
            b'{' | b'[' if !in_string => depth += 1,
            b'}' | b']' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(line[at + 1..].iter().find(|byte| !is_space(byte)) == Some(&b'{'));
                }
            }
            _ => {}
        }
    }
    // It could also be a broken file with an object in each line. In strings, there are no line breaks, and an object rarely has another one with the same first key right
    // at the start of a line.
    let is_broken = in_string || others.iter().all(is_space) || key > 0 && others[1..].starts_with(&line[..key]);
    Some(!is_broken || others.is_empty())
}

/// Lines for some objects in a part of a file, only to find out what they are like. In the middle of the file, it's a guess where an object starts: most of them have the same
/// first key, and what comes after the right place only has whole objects.
pub fn some_lines(start: &[u8], part: &[u8], is_start: bool) -> Vec<u8> {
    let lines = |from: usize, before: Before| -> Option<Vec<u8>> {
        let (mut objects, pool) = (Objects::default(), Arc::default());
        let bytes = &part[from..];
        let mut piece = Fetched::new(FileBytes::Buffer([bytes, &[0; LINES_SLACK]].concat(), bytes.len()), Arc::clone(&pool), None);
        objects.mark(&mut piece, &pool);
        objects.separate(&mut piece, before, &pool);
        let end = piece.ranges[0].iter().rposition(|byte| *byte == b'\n')? + 1;
        Some(piece.ranges[0][..end].to_vec())
    };
    if is_start {
        return lines(0, Before::default()).unwrap_or_default();
    }
    let first = seen(start).map_or(0, |(first, ..)| first);
    let nesting = Nesting { depth: (first == b'[') as i64, first, last: b',', is_apart: true };
    let quotes: Vec<usize> = start.iter().enumerate().filter(|(_, byte)| **byte == b'"').map(|(at, _)| at).take(2).collect();
    let [from, to] = quotes[..] else { return vec![] };
    let key = &start[from..=to];
    let starts = part.windows(key.len()).enumerate().filter(|(_, bytes)| *bytes == key).filter_map(|(at, _)| {
        let before = part[..at].iter().rposition(|byte| !is_space(byte))?;
        (part[before] == b'{').then_some(before)
    });
    // Some of these can be nested objects.
    let is_whole = |lines: &Vec<u8>| lines.split(|byte| *byte == b'\n').all(|line| line.iter().find(|byte| !is_space(byte)).is_none_or(|byte| *byte == b'{'));
    starts.take(8).filter_map(|at| lines(at, Before { nesting, ..Before::default() })).find(is_whole).unwrap_or_default()
}

/// What's known about a piece. This keeps its memory, for the next ones.
#[derive(Default)]
pub struct Objects {
    marks: Vec<BlockMarks>,
    /// How many bytes it has.
    len: usize,
    /// If the first byte is escaped, whether that changes what's in a string.
    escapes_quote: bool,
    /// Whether there are line breaks in strings, if it starts outside of one and if it starts in one.
    has_broken_strings: [bool; 2],
    /// Where line breaks were added, as places in the result.
    added: Vec<u32>,
    seen: Seen,
}

impl Objects {
    pub fn size(&self) -> usize {
        self.marks.capacity() * size_of::<BlockMarks>() + self.added.capacity() * size_of::<u32>()
    }

    /// Where line breaks were added to a piece.
    pub fn added(&self) -> &[u32] {
        &self.added
    }

    pub fn clear(&mut self) {
        self.added.clear();
    }

    /// Takes a piece, and gives back a copy with spaces instead of line breaks. Without a buffer of its own, it gets one from the pool.
    pub fn mark(&mut self, piece: &mut Fetched, pool: &Arc<BufferPool>) -> After {
        let len = piece.ranges[0].len();
        let (whole, rest) = (len / BLOCK, len % BLOCK);
        if self.marks.len() < whole + 1 {
            self.marks.resize(whole + 1, BlockMarks::default());
        }
        (self.len, self.seen) = (len, seen(&piece.ranges[0]));
        self.added.clear();
        let slashes = piece.ranges[0].iter().take_while(|byte| **byte == b'\\').count();
        self.escapes_quote = piece.ranges[0].get(slashes) == Some(&b'"');

        let mut copy = match piece.ranges[0] {
            FileBytes::Buffer(..) => None,
            _ => Some(pool.take(len + LINES_SLACK)),
        };
        let (from, to) = match (&mut piece.ranges[0], &mut copy) {
            (FileBytes::Buffer(buffer, _), _) => (buffer.as_ptr(), buffer.as_mut_ptr()),
            (bytes, Some(copy)) => (bytes.as_ptr(), copy.as_mut_ptr()),
            _ => unreachable!("there's a copy"),
        };
        assert!(!matches!(&piece.ranges[0], FileBytes::Buffer(buffer, _) if buffer.len() < len + LINES_SLACK));
        let kernel = kernels::brackets();
        let mut state = Brackets { outside: [0; 2], all: [0; 2], bytes: from, text: to, marks: self.marks.as_mut_ptr(), in_string: 0, is_escaped: 0, breaks_in: 0, breaks_outside: 0 };
        if whole > 0 {
            unsafe { kernel(&mut state, whole) };
        }
        // What comes after the end isn't a part of it. The last backslash can escape whatever is in the next piece.
        let was_escaped = state.is_escaped == 1;
        let mut last = [0; BLOCK];
        unsafe {
            last[..rest].copy_from_slice(std::slice::from_raw_parts(from.add(whole * BLOCK), rest));
            (state.bytes, state.text, state.marks) = (last.as_ptr(), last.as_mut_ptr(), self.marks.as_mut_ptr().add(whole));
            kernel(&mut state, 1);
            to.add(whole * BLOCK).copy_from_nonoverlapping(last.as_ptr(), rest);
            to.add(len).write_bytes(0, LINES_SLACK);
        }
        if let Some(copy) = copy {
            let reservation = piece.take_reservation();
            *piece = Fetched::new(FileBytes::Buffer(copy, len), pool.clone(), reservation);
        }

        self.has_broken_strings = [state.breaks_in != 0, state.breaks_outside != 0];
        let [outside, all] = [state.outside, state.all].map(|[opened, closed]| opened as i64 - closed as i64);
        let slashes_at_end = last[..rest].iter().rev().take_while(|byte| **byte == b'\\').count();
        let is_escaped = (slashes_at_end % 2 == 1) != (slashes_at_end == rest && was_escaped);
        let ends = |in_string: bool| State(if in_string { IN_STRING } else { 0 } | if is_escaped { ESCAPED } else { 0 });
        let of = [(ends(state.in_string != 0), outside), (ends(state.in_string == 0), all - outside)];
        let of = |start: usize| match start as u8 {
            start if start & ESCAPED == 0 => of[start as usize],
            // One backslash less escapes something.
            start if slashes == len => (State(start & IN_STRING | if len % 2 == 0 { ESCAPED } else { 0 }), 0),
            start => of[self.starts_in_string(State(start)) as usize],
        };
        let of: [(State, i64); STATES] = std::array::from_fn(of);
        After { states: of.map(|(state, _)| state), depths: of.map(|(_, depth)| depth), seen: (len > 0).then_some(self.seen) }
    }

    /// Whether everything that comes after backslashes at the start is in a string up to the next quote.
    fn starts_in_string(&self, state: State) -> bool {
        (state.0 & IN_STRING != 0) != (state.0 & ESCAPED != 0 && self.escapes_quote)
    }

    /// Changes what [`Self::mark`] has returned, so that each object is in a line of its own.
    pub fn separate(&mut self, piece: &mut Fetched, before: Before, pool: &Arc<BufferPool>) {
        let FileBytes::Buffer(buffer, len) = &mut piece.ranges[0] else { unreachable!("it has its own buffer") };
        debug_assert!(*len == self.len);
        let in_string = self.starts_in_string(before.state);
        let flip = if in_string { u64::MAX } else { 0 };
        if self.has_broken_strings[in_string as usize] {
            // That's an error, so the lines have to end there.
            for (number, block) in self.marks[..self.len.div_ceil(BLOCK)].iter().enumerate() {
                let mut breaks = block.breaks & (block.strings ^ flip);
                while breaks != 0 {
                    buffer[number * BLOCK + breaks.trailing_zeros() as usize] = b'\n';
                    breaks &= breaks - 1;
                }
            }
        }

        let first = if before.nesting.first == 0 { self.seen.map_or(0, |(first, ..)| first) } else { before.nesting.first };
        let nesting = Nesting { first, ..before.nesting };
        let between = nesting.between();
        let mut depth = nesting.depth;
        let needs_break = depth == between && !nesting.is_apart && matches!(nesting.last, b'}' | b']');
        let mut gap = Gap { text: buffer, is_array: between == 1, depth, last: nesting.last, needs_break, added: &mut self.added };
        // Where the bytes start that aren't in an object, if none is open.
        let mut from = 0;
        for (number, block) in self.marks[..self.len.div_ceil(BLOCK)].iter().enumerate() {
            let strings = block.strings ^ flip;
            let (opening, closing) = (block.opening & !strings, block.closing & !strings);
            let mut left = opening | closing;
            if left == 0 {
                continue;
            }
            if depth - closing.count_ones() as i64 > between {
                depth += opening.count_ones() as i64 - closing.count_ones() as i64;
                continue;
            }
            while left != 0 {
                let place = left.trailing_zeros();
                let at = number * BLOCK + place as usize;
                left &= left - 1;
                if opening >> place & 1 == 1 {
                    if depth == between {
                        gap.fill(from..at);
                        gap.start(at);
                    }
                    depth += 1;
                } else {
                    depth -= 1;
                    if depth == between {
                        from = at + 1;
                        (gap.depth, gap.last, gap.needs_break) = (depth, b'}', true);
                    }
                }
            }
        }
        if depth <= between {
            gap.fill(from..self.len);
        }
        if !self.added.is_empty() {
            self.add_breaks(piece, pool);
        }
    }

    fn add_breaks(&mut self, piece: &mut Fetched, pool: &Arc<BufferPool>) {
        let len = self.len + self.added.len();
        let mut all = pool.take(len + LINES_SLACK);
        let (bytes, mut done) = (&piece.ranges[0], 0);
        for (number, place) in self.added.iter_mut().enumerate() {
            let at = *place as usize;
            all[done + number..at + number].copy_from_slice(&bytes[done..at]);
            all[at + number] = b'\n';
            (done, *place) = (at, (at + number) as u32);
        }
        all[done + self.added.len()..len].copy_from_slice(&bytes[done..]);
        all[len..].fill(0);
        let reservation = piece.take_reservation();
        *piece = Fetched::new(FileBytes::Buffer(all, len), pool.clone(), reservation);
    }
}

/// See [`Seen`]. The mark for UTF-8 at the start of a file counts as spaces for the first one.
fn seen(bytes: &[u8]) -> Seen {
    let last = bytes.iter().rposition(|byte| !is_space(byte))?;
    let first = bytes[..=last].iter().find(|byte| !is_space(byte) && !b"\xef\xbb\xbf".contains(byte));
    Some((first.copied().unwrap_or(0), bytes[last], last + 1 < bytes.len()))
}

/// What's between two objects.
struct Gap<'a> {
    text: &'a mut [u8],
    is_array: bool,
    depth: i64,
    /// The last byte that isn't a space.
    last: u8,
    /// Whether an object has ended, but not its line.
    needs_break: bool,
    /// Where line breaks have to be added.
    added: &'a mut Vec<u32>,
}

impl Gap<'_> {
    fn fill(&mut self, places: std::ops::Range<usize>) {
        for at in places {
            let byte = self.text[at];
            if !is_space(&byte) {
                let is_fine = match byte {
                    // If an object ends with the wrong bracket, others notice it.
                    b',' => self.is_array && self.depth == 1 && matches!(self.last, b'}' | b']'),
                    b'[' => self.is_array && self.depth == 0,
                    b']' => self.is_array && self.depth == 1 && self.last != b',',
                    _ => false,
                };
                self.depth += matches!(byte, b'[' | b'{') as i64 - matches!(byte, b']' | b'}') as i64;
                self.last = byte;
                if !is_fine {
                    self.end_line(at);
                    if byte == b'{' {
                        self.text[at] = AFTER_ARRAY;
                    }
                    continue;
                }
            }
            self.text[at] = if std::mem::take(&mut self.needs_break) { b'\n' } else { b' ' };
        }
    }

    /// An object starts, or something else that isn't one.
    fn start(&mut self, at: usize) {
        self.end_line(at);
        if self.is_array && !matches!(self.last, b'[' | b',') && self.text[at] == b'{' {
            self.text[at] = NO_COMMA;
        }
    }

    fn end_line(&mut self, at: usize) {
        if std::mem::take(&mut self.needs_break) {
            self.added.push(at as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snappy::tests::Random;

    /// The lines of a file that comes in pieces of these sizes, without empty ones, and where each one starts in the file. Also what comes before its end.
    fn lines(file: &[u8], mut size: impl FnMut() -> usize) -> (Vec<(u64, String)>, Before) {
        let (mut objects, pool) = (Objects::default(), Arc::default());
        let (mut before, mut from) = (Before::default(), 0);
        let mut all: Vec<(u64, u8)> = vec![];
        while from < file.len() {
            let to = file.len().min(from + size());
            let bytes = &file[from..to];
            // They're either in a buffer that can be changed, or not.
            let data = if from % 2 == 0 { FileBytes::Buffer([bytes, &[b'"'; LINES_SLACK]].concat(), bytes.len()) } else { FileBytes::Shared(Arc::new(file.to_vec()), from..to) };
            let mut piece = Fetched::new(data, Arc::clone(&pool), None);
            let after = objects.mark(&mut piece, &pool);
            objects.separate(&mut piece, before, &pool);
            let place = |at: usize| from + at - objects.added().partition_point(|added| (*added as usize) < at);
            all.extend(piece.ranges[0].iter().enumerate().map(|(at, byte)| (place(at) as u64, *byte)));
            (before, from) = (after.of(before), to);
        }
        let lines = all.split(|(_, byte)| *byte == b'\n').filter_map(|line| {
            let line = &line[line.iter().position(|(_, byte)| !is_space(byte))?..];
            let text: Vec<u8> = line.iter().map(|(_, byte)| *byte).collect();
            Some((line[0].0, String::from_utf8_lossy(text.trim_ascii()).into_owned()))
        });
        (lines.collect(), before)
    }

    fn whole(file: &str) -> Vec<String> {
        lines(file.as_bytes(), || usize::MAX / 2).0.into_iter().map(|(_, line)| line).collect()
    }

    #[test]
    fn one_object_in_each_line() {
        for (file, expected) in [
            ("[{},{\"a\":[1,{}]}]", &["{}", "{\"a\":[1,{}]}"][..]),
            ("\u{feff}[\n {\"a\":\n\"]}\\\"{\"}\n,\r\n{}\n]\n", &["\u{feff}   {\"a\": \"]}\\\"{\"}", "{}"]),
            ("{}{}\n{\n} {}", &["{}", "{}", "{ }", "{}"]),
            ("[{}]\n[{}, {}][]", &["{}", "{}", "{}"]),
            ("", &[]), ("[]", &[]), (" [ ] ", &[]),
            // What's wrong stays in a line that isn't an object.
            ("[{} {}]", &["{}", "\u{1}}"]), ("[{},,{}]", &["{}", ",{}"]), ("[{},{},]", &["{}", "{}", "]"]), ("[,{}]", &[",{}"]), ("[{}],", &["{}", ","]), ("[{}]]", &["{}", "]"]),
            ("[{}]{}", &["{}", "\u{2}}"]), ("[1,2]", &["1,2"]), ("[{},[{}]]", &["{}", "[{}]"]), ("[{},null]", &["{}", "null"]), ("{},{}", &["{}", ",{}"]), ("{}]{}", &["{}", "]\u{2}}"]),
            ("[{\"a\": \"x\ny\"}]", &["{\"a\": \"x", "y\"}"]),
        ] {
            assert_eq!(whole(file), expected, "{file:?}");
        }
    }

    #[test]
    fn any_pieces() {
        const WORDS: [&str; 24] = [
            "{", "}", "[", "]", ",", "\"", "\\", "\\\\", "\\\"", "\n", " ", "{}", "},", "{\"a\": 1}", ",\n  {\"a\": [1, {\"b\": \"}\\\\\"}]}", "[{\"x\": \"[\"}", "\u{feff}", "é", "\r\n\t", "1", "\"a\"", ":", "}\n{", "text that is a bit longer than all of the others, so that some blocks have nothing in them at all",
        ];
        // After a line that isn't an object, nothing matters.
        let until_error = |(mut lines, before): (Vec<(u64, String)>, Before)| {
            let error = lines.iter().position(|(_, line)| !line.trim_start_matches('\u{feff}').trim_start().starts_with('{'));
            if let Some(error) = error {
                lines.truncate(error + 1);
                lines[error].1 = lines[error].1.chars().take(1).collect();
            }
            (lines, error.is_none().then_some(before))
        };
        let mut random = Random(5);
        for round in 0..4000 {
            let mut file = ["", "[", "{\"a\": 1}", "[\n {\"a\": 1}, "][random.below(4)].to_string();
            (0..random.below(if round % 10 == 0 { 200 } else { 12 })).for_each(|_| file += WORDS[random.below(WORDS.len())]);
            let expected = until_error(lines(file.as_bytes(), || usize::MAX / 2));
            for most in [1, 2, 7, 100] {
                let found = until_error(lines(file.as_bytes(), || 1 + random.below(most)));
                assert_eq!(found, expected, "{file:?} in pieces of up to {most} bytes");
            }
        }
    }

    #[test]
    fn lines_from_the_middle() {
        let object = |id: usize| format!("{{\n  \"id\": {id}, \"user\": {{\"id\": {}, \"name\": \"}}, {{\"}}, \"list\": [{{\"id\": 1}}, {{\"id\": 2}}]\n}}", id + 1000);
        let objects: Vec<String> = (0..100).map(object).collect();
        let lines: Vec<String> = objects.iter().map(|object| object.replace('\n', " ")).collect();
        for file in [format!("[\n{}\n]", objects.join(",\n ")), objects.concat(), objects.join("\n")] {
            for from in (0..file.len()).step_by(37) {
                let to = file.len().min(from + 700);
                let found = some_lines(file.as_bytes(), &file.as_bytes()[from..to], from == 0);
                let found: Vec<&str> = str::from_utf8(&found).unwrap().split('\n').map(|line| line.trim()).filter(|line| !line.is_empty()).collect();
                // Right before the end, there may be nothing that shows that these are nested.
                if to < file.len() || from == 0 {
                    assert!(found.iter().all(|line| lines.iter().any(|expected| expected == line)), "{found:?} from {from}");
                    assert!(found.len() >= 2, "{found:?} from {from}");
                }
            }
        }
        assert!(some_lines(b"[1, 2]", b", 2]", false).is_empty());
    }

    #[test]
    fn whether_objects_are_apart() {
        for (start, expected) in [
            ("", None), (" \n\u{a}", None), ("{}", Some(false)), ("\u{feff}{\"a\": 1}\n{\n", Some(false)), ("{\"a\": \"}\"}\n", Some(false)), ("{} {}\n", Some(true)), ("{}{}", Some(true)), ("{\n \"", Some(true)), ("{\n", Some(false)),
            ("\n [", Some(true)), ("{\"a\": [\n1]}", Some(true)), ("5\n", Some(false)), ("{\"a\": 1} x", Some(false)),
            // These are broken.
            ("{\"a\": \"x\n{\"a\": \"x\"}\n", Some(false)), ("{\"a\": 1\n{\"a\": 2}\n", Some(false)), ("{\"a\": \"\\\"}\n", Some(false)), ("{\"a\": [1}\n", Some(false)),
        ] {
            assert_eq!(are_apart(start.as_bytes()), expected, "{start:?}");
        }
    }
}
