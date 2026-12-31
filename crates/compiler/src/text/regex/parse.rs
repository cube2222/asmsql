//! Reads regular expressions, with the syntax and the meaning that they have in RE2, which DuckDB uses. Except that `\w`, `\d`,
//! `\s` and `\b` are about all of Unicode, as in Rust's `regex`, which DataFusion uses.

use crate::text::case::with_cases;
use regex_syntax::hir::{Class, HirKind};
use std::{collections::BTreeMap, sync::{Arc, LazyLock}};

/// Characters, as ranges of their numbers that are sorted, and with gaps between them. Some have hundreds of these.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Set(pub Arc<[(u32, u32)]>);

const LAST: u32 = char::MAX as u32;

impl Set {
    pub fn new(mut ranges: Vec<(u32, u32)>) -> Set {
        ranges.sort();
        let mut all: Vec<(u32, u32)> = vec![];
        for (from, to) in ranges {
            match all.last_mut() {
                Some(last) if from <= last.1.saturating_add(1) => last.1 = last.1.max(to),
                _ => all.push((from, to)),
            }
        }
        Set(all.into())
    }

    pub fn all() -> Set {
        Set::new(vec![(0, LAST)])
    }

    fn of(chars: impl IntoIterator<Item = char>) -> Set {
        Set::new(chars.into_iter().map(|char| (char as u32, char as u32)).collect())
    }

    pub fn contains(&self, char: u32) -> bool {
        self.has_any(char, char)
    }

    /// Whether any of the characters between these two is in there.
    pub fn has_any(&self, from: u32, to: u32) -> bool {
        self.0.get(self.0.partition_point(|range| range.1 < from)).is_some_and(|range| range.0 <= to)
    }

    pub fn overlaps(&self, other: &Set) -> bool {
        let (few, many) = if self.0.len() < other.0.len() { (self, other) } else { (other, self) };
        few.0.iter().any(|(from, to)| many.has_any(*from, *to))
    }

    pub fn ascii(&self) -> Set {
        Set(self.0.iter().filter(|(from, _)| *from < 0x80).map(|(from, to)| (*from, (*to).min(0x7f))).collect())
    }

    fn negated(&self) -> Set {
        let starts = [0].into_iter().chain(self.0.iter().map(|(_, to)| to + 1));
        let ends = self.0.iter().map(|(from, _)| from.checked_sub(1)).chain([Some(LAST)]);
        Set(starts.zip(ends).filter_map(|(from, to)| to.filter(|to| from <= *to).map(|to| (from, to))).collect())
    }

    /// Adds the characters that only differ in their case.
    fn with_cases(self) -> Set {
        let mut all = self.0.to_vec();
        let mut add = |char: char, others: &[char]| {
            if self.contains(char as u32) {
                all.extend(others.iter().map(|other| (*other as u32, *other as u32)));
            }
        };
        if self.0.iter().all(|(_, to)| *to < 0x80) {
            for char in 'a'..='z' {
                let upper = char.to_ascii_uppercase();
                // The sign for Kelvin, and an old way to write an s.
                let other = if char == 'k' { Some('\u{212a}') } else { Some('\u{17f}').filter(|_| char == 's') };
                add(char, &[Some(upper), other].into_iter().flatten().collect::<Vec<_>>());
                add(upper, &[Some(char), other].into_iter().flatten().collect::<Vec<_>>());
            }
        } else {
            CASES.iter().for_each(|(char, others)| add(*char, others));
        }
        Set::new(all)
    }
}

/// All characters that are the same as others if their case doesn't matter, with these others.
static CASES: LazyLock<BTreeMap<char, Vec<char>>> = LazyLock::new(|| {
    // For each character an earlier one that's the same, if there is one.
    let mut earlier: BTreeMap<char, char> = BTreeMap::new();
    let first = |earlier: &BTreeMap<char, char>, mut char: char| {
        while let Some(before) = earlier.get(&char) {
            char = *before;
        }
        char
    };
    for char in with_cases() {
        let only = |mut cases: Box<dyn Iterator<Item = char>>| cases.next().filter(|_| cases.next().is_none());
        for case in [only(Box::new(char.to_lowercase())), only(Box::new(char.to_uppercase()))].into_iter().flatten() {
            // A Turkish letter that isn't the lowercase of any other for everyone else.
            if case == char || char == '\u{131}' {
                continue;
            }
            let [a, b] = [char, case].map(|char| first(&earlier, char));
            if a != b {
                earlier.insert(a.max(b), a.min(b));
            }
        }
    }
    let mut groups: BTreeMap<char, Vec<char>> = BTreeMap::new();
    for char in earlier.keys() {
        let first = first(&earlier, *char);
        groups.entry(first).or_insert_with(|| vec![first]).push(*char);
    }
    let others = |char: char, group: &Vec<char>| group.iter().copied().filter(|other| *other != char).collect();
    groups.values().flat_map(|group| group.iter().map(|char| (*char, others(*char, group)))).collect()
});

/// What `\w` stands for, and what `\b` is about.
pub static WORD: LazyLock<Set> = LazyLock::new(|| unicode(r"\w").expect("it exists"));

/// The characters of a class in Unicode 16.0. `None` if there's no class with this name.
pub fn unicode(class: &str) -> Option<Set> {
    match regex_syntax::parse(class).ok()?.into_kind() {
        HirKind::Class(Class::Unicode(class)) => Some(Set::new(class.iter().map(|range| (range.start() as u32, range.end() as u32)).collect())),
        // There's only one of them.
        HirKind::Literal(char) => Some(Set::of(std::str::from_utf8(&char.0).ok()?.chars())),
        _ => None,
    }
}

/// What a part of a pattern matches.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Node {
    /// One of these characters.
    Set(Set),
    /// One after the other. Without any, it's the empty string.
    All(Vec<Node>),
    /// The first one that works.
    Any(Vec<Node>),
    /// As often as possible, or as rarely as possible if it isn't greedy.
    Repeat { node: Box<Node>, min: usize, max: Option<usize>, greedy: bool },
    /// Remembers where it was. Groups are numbered by their opening parentheses, from 1 on.
    Group { number: usize, node: Box<Node> },
    /// Only a certain place.
    At(Place),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    Start,
    End,
    LineStart,
    LineEnd,
    /// Between a character that's part of a word and one that isn't, or not there.
    WordEnd,
    NotWordEnd,
    /// Only the first or the last end of a word.
    BeforeWord,
    AfterWord,
}

impl Place {
    /// Whether it depends on which characters are around it.
    pub fn is_about_words(self) -> bool {
        matches!(self, Place::WordEnd | Place::NotWordEnd | Place::BeforeWord | Place::AfterWord)
    }
}

/// What can be switched on and off along the way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags {
    pub ignores_case: bool,
    /// Whether `.` also stands for the end of a line.
    pub dot_is_any: bool,
    /// Whether `^` and `$` are about lines.
    lines: bool,
    /// Whether repetitions aren't greedy unless they say so.
    swapped: bool,
}

/// Larger numbers aren't allowed in repetitions.
const MOST_REPEATED: usize = 1000;
const DEEPEST: usize = 200;

/// Reads a pattern. Also returns how many groups it has. The error says what's wrong with it, or not supported.
pub fn parse(pattern: &str, flags: Flags) -> Result<(Node, usize), String> {
    let mut parser = Parser { rest: pattern, flags, groups: 0, depth: 0 };
    let node = parser.any()?;
    if !parser.rest.is_empty() {
        return Err("it has a `)` without a `(`".into());
    }
    Ok((node, parser.groups))
}

/// The pattern for exactly this text.
pub fn literal(text: &str, flags: Flags) -> Node {
    let parser = Parser { rest: "", flags, groups: 0, depth: 0 };
    Node::All(text.chars().map(|char| parser.single(char)).collect())
}

struct Parser<'a> {
    rest: &'a str,
    flags: Flags,
    groups: usize,
    depth: usize,
}

impl Parser<'_> {
    fn eat(&mut self, text: &str) -> bool {
        let rest = self.rest.strip_prefix(text);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn next(&mut self) -> Option<char> {
        let mut chars = self.rest.chars();
        let char = chars.next();
        self.rest = chars.as_str();
        char
    }

    fn single(&self, char: char) -> Node {
        let set = Set::of([char]);
        Node::Set(if self.flags.ignores_case { set.with_cases() } else { set })
    }

    fn any(&mut self) -> Result<Node, String> {
        self.depth += 1;
        if self.depth > DEEPEST {
            return Err("it has too many groups inside of each other".into());
        }
        let mut options = vec![self.all()?];
        while self.eat("|") {
            options.push(self.all()?);
        }
        self.depth -= 1;
        Ok(if options.len() == 1 { options.pop().unwrap() } else { Node::Any(options) })
    }

    fn all(&mut self) -> Result<Node, String> {
        let mut nodes = vec![];
        while !self.rest.is_empty() && !self.rest.starts_with(['|', ')']) {
            let Some(node) = self.part()? else { continue };
            nodes.extend(node);
        }
        Ok(if nodes.len() == 1 { nodes.pop().unwrap() } else { Node::All(nodes) })
    }

    /// One part with its repetition. Several for quoted text, and `None` if it only changed the flags.
    fn part(&mut self) -> Result<Option<Vec<Node>>, String> {
        if self.eat("\\Q") {
            let (text, rest) = self.rest.split_once("\\E").unwrap_or((self.rest, ""));
            let mut nodes: Vec<Node> = text.chars().map(|char| self.single(char)).collect();
            self.rest = rest;
            if let Some(last) = nodes.pop() {
                nodes.push(self.repeated(last)?);
            }
            return Ok(Some(nodes));
        }
        let node = match self.next().expect("there's something left") {
            '(' => match self.group()? {
                Some(node) => node,
                None => return Ok(None),
            },
            '[' => Node::Set(self.class()?),
            '.' if self.flags.dot_is_any => Node::Set(Set::all()),
            '.' => Node::Set(Set::of(['\n']).negated()),
            '^' => Node::At(if self.flags.lines { Place::LineStart } else { Place::Start }),
            '$' => Node::At(if self.flags.lines { Place::LineEnd } else { Place::End }),
            char @ ('*' | '+' | '?') => return Err(format!("there's nothing before `{char}` to repeat")),
            '\\' => self.escaped()?,
            char => self.single(char),
        };
        Ok(Some(vec![self.repeated(node)?]))
    }

    fn repeated(&mut self, node: Node) -> Result<Node, String> {
        let Some((min, max)) = self.repetition()? else { return Ok(node) };
        let greedy = !self.eat("?") ^ self.flags.swapped;
        let rest = self.rest;
        if self.repetition()?.is_some() {
            return Err(format!("it repeats a repetition with `{}`", &rest[..rest.len() - self.rest.len()]));
        }
        Ok(Node::Repeat { node: Box::new(node), min, max, greedy })
    }

    fn repetition(&mut self) -> Result<Option<(usize, Option<usize>)>, String> {
        for (text, range) in [("*", (0, None)), ("+", (1, None)), ("?", (0, Some(1)))] {
            if self.eat(text) {
                return Ok(Some(range));
            }
        }
        // Anything else in braces is just text.
        let Some((inside, rest)) = self.rest.strip_prefix('{').and_then(|rest| rest.split_once('}')) else { return Ok(None) };
        let number = |text: &str| (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())).then(|| text.parse().unwrap_or(usize::MAX));
        let range = match inside.split_once(',') {
            None => number(inside).map(|count| (count, Some(count))),
            Some((min, "")) => number(min).map(|min| (min, None)),
            Some((min, max)) => number(min).zip(number(max)).map(|(min, max)| (min, Some(max))),
        };
        let Some((min, max)) = range else { return Ok(None) };
        if min.max(max.unwrap_or(0)) > MOST_REPEATED || max.is_some_and(|max| max < min) {
            return Err(format!("`{{{inside}}}` isn't a valid repetition. {MOST_REPEATED} is the largest number"));
        }
        self.rest = rest;
        Ok(Some((min, max)))
    }

    /// After the `(`. `None` if it's only about flags.
    fn group(&mut self) -> Result<Option<Node>, String> {
        let before = self.flags;
        let mut number = None;
        if self.eat("?P<") {
            let Some((name, rest)) = self.rest.split_once('>') else { return Err("the name of a group doesn't end".into()) };
            if name.is_empty() || !name.chars().all(|char| char.is_alphanumeric() || char == '_') {
                return Err(format!("`{name}` isn't a valid name of a group"));
            }
            self.rest = rest;
            self.groups += 1;
            number = Some(self.groups);
        } else if self.eat("?") {
            let mut value = true;
            loop {
                match self.next() {
                    Some('i') => self.flags.ignores_case = value,
                    Some('m') => self.flags.lines = value,
                    Some('s') => self.flags.dot_is_any = value,
                    Some('U') => self.flags.swapped = value,
                    Some('-') if value => value = false,
                    Some(':') => break,
                    Some(')') => return Ok(None),
                    _ => return Err("it has a kind of group that isn't supported".into()),
                }
            }
        } else {
            self.groups += 1;
            number = Some(self.groups);
        }
        let node = self.any()?;
        if !self.eat(")") {
            return Err("it has a `(` without a `)`".into());
        }
        self.flags = before;
        Ok(Some(number.map_or(node.clone(), |number| Node::Group { number, node: Box::new(node) })))
    }

    /// After a `\`, outside of brackets.
    fn escaped(&mut self) -> Result<Node, String> {
        // The ones from `Z` on only PostgreSQL has.
        let places = [
            ("A", Place::Start), ("z", Place::End), ("b", Place::WordEnd), ("B", Place::NotWordEnd),
            ("Z", Place::End), ("y", Place::WordEnd), ("Y", Place::NotWordEnd), ("m", Place::BeforeWord), ("M", Place::AfterWord),
        ];
        for (text, place) in places {
            if self.eat(text) {
                return Ok(Node::At(place));
            }
        }
        if let Some(set) = self.kind()? {
            return Ok(Node::Set(set));
        }
        self.escaped_char().map(|char| self.single(char))
    }

    /// `\d`, `\p{Greek}` and so on. `None` if it's something else.
    fn kind(&mut self) -> Result<Option<Set>, String> {
        let before = self.rest;
        let Some(kind) = self.next() else { return Ok(None) };
        let is_other = kind.is_ascii_uppercase();
        Ok(Some(match kind.to_ascii_lowercase() {
            'w' if is_other => WORD.negated(),
            'w' => WORD.clone(),
            'd' | 's' => unicode(&format!(r"\{kind}")).expect("it exists"),
            'p' => {
                let name = match self.rest.strip_prefix('{') {
                    Some(rest) => rest.split_once('}'),
                    None => self.rest.chars().next().map(|char| self.rest.split_at(char.len_utf8())),
                };
                let Some((name, rest)) = name else { return Err(r"`\p` needs the name of a class".into()) };
                self.rest = rest;
                let (positive, is_not) = name.strip_prefix('^').map_or((name, false), |name| (name, true));
                let set = match positive {
                    // Half of a character in UTF-16. There are none in valid text.
                    "Cs" => Some(Set::new(vec![])),
                    _ => unicode(&format!(r"\p{{{positive}}}")),
                };
                let Some(set) = set else { return Err(format!("there are no characters called `{name}`")) };
                self.group_of(set, is_other != is_not)
            }
            _ => {
                self.rest = before;
                return Ok(None);
            }
        }))
    }

    /// All characters of a class, or all others.
    fn group_of(&self, set: Set, is_other: bool) -> Set {
        let set = if self.flags.ignores_case { set.with_cases() } else { set };
        if is_other { set.negated() } else { set }
    }

    fn escaped_char(&mut self) -> Result<char, String> {
        let start = self.rest;
        let Some(char) = self.next() else { return Err("it ends with `\\`".into()) };
        let octal = |parser: &mut Self, first: u32, most: usize| {
            let mut number = first;
            for _ in 0..most {
                let Some(digit) = parser.rest.chars().next().and_then(|char| char.to_digit(8)) else { break };
                number = number * 8 + digit;
                parser.next();
            }
            char::from_u32(number).expect("it's small enough")
        };
        match char {
            '0' => Ok(octal(self, 0, 2)),
            // A single digit is a reference to a group.
            '1'..='7' if self.rest.starts_with(|char: char| char.is_digit(8)) => Ok(octal(self, char as u32 - '0' as u32, 2)),
            '1'..='9' => Err(format!("references to groups, such as `\\{char}`, aren't supported")),
            'a' => Ok('\u{7}'),
            'f' => Ok('\u{c}'),
            'n' => Ok('\n'),
            'r' => Ok('\r'),
            't' => Ok('\t'),
            'v' => Ok('\u{b}'),
            'x' => {
                let digits = match self.rest.strip_prefix('{') {
                    Some(rest) => rest.split_once('}'),
                    None => self.rest.split_at_checked(2),
                };
                let number = digits.and_then(|(digits, rest)| Some((u32::from_str_radix(digits, 16).ok().and_then(char::from_u32)?, rest)));
                let Some((char, rest)) = number else { return Err("`\\x` needs the number of a character".into()) };
                self.rest = rest;
                Ok(char)
            }
            _ if char.is_ascii_punctuation() || char.is_ascii_whitespace() => Ok(char),
            _ => Err(format!("`\\{}` isn't supported", start.chars().next().unwrap())),
        }
    }

    /// After a `[`.
    fn class(&mut self) -> Result<Set, String> {
        let negated = self.eat("^");
        let (mut ranges, mut is_first) = (vec![], true);
        while is_first || !self.eat("]") {
            is_first = false;
            if let Some((name, rest)) = self.rest.strip_prefix("[:").and_then(|rest| rest.split_once(":]")) {
                let (name, is_other) = name.strip_prefix('^').map_or((name, false), |name| (name, true));
                let Some(set) = named(name) else { return Err(format!("there are no characters called `{name}`")) };
                ranges.extend_from_slice(&self.group_of(set, is_other).0);
                self.rest = rest;
                continue;
            }
            if let Some(rest) = self.rest.strip_prefix('\\') {
                let before = std::mem::replace(&mut self.rest, rest);
                if let Some(set) = self.kind()? {
                    ranges.extend_from_slice(&set.0);
                    continue;
                }
                self.rest = before;
            }
            let from = self.class_char()?;
            let is_range = self.rest.starts_with('-') && !self.rest.starts_with("-]") && self.rest.len() > 1;
            let to = if is_range { self.next().and_then(|_| self.class_char().ok()) } else { Some(from) };
            let Some(to) = to.filter(|to| from <= *to) else { return Err("a range of characters isn't valid".into()) };
            let range = Set::new(vec![(from as u32, to as u32)]);
            ranges.extend_from_slice(&if self.flags.ignores_case { range.with_cases() } else { range }.0);
        }
        let set = Set::new(ranges);
        Ok(if negated { set.negated() } else { set })
    }

    fn class_char(&mut self) -> Result<char, String> {
        match self.next() {
            Some('\\') => self.escaped_char(),
            Some(char) => Ok(char),
            None => Err("it has a `[` without a `]`".into()),
        }
    }
}

/// `[:alpha:]` and so on. All of them only have ASCII, also `[:word:]`.
fn named(name: &str) -> Option<Set> {
    let is_in: fn(&char) -> bool = match name {
        "alnum" => char::is_ascii_alphanumeric,
        "alpha" => char::is_ascii_alphabetic,
        "ascii" => char::is_ascii,
        "blank" => |char| [' ', '\t'].contains(char),
        "cntrl" => char::is_ascii_control,
        "digit" => char::is_ascii_digit,
        "graph" => char::is_ascii_graphic,
        "lower" => char::is_ascii_lowercase,
        "print" => |char| char.is_ascii_graphic() || *char == ' ',
        "punct" => char::is_ascii_punctuation,
        "space" => |char| (' '..=' ').contains(char) || ('\t'..='\r').contains(char),
        "upper" => char::is_ascii_uppercase,
        "word" => |char| char.is_ascii_alphanumeric() || *char == '_',
        "xdigit" => char::is_ascii_hexdigit,
        _ => return None,
    };
    Some(Set::of(('\0'..='\u{7f}').filter(is_in)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets() {
        let set = |pattern: &str| match parse(pattern, Flags::default()) {
            Ok((Node::Set(set), 0)) => set.0.to_vec(),
            other => panic!("{pattern}: {other:?}"),
        };
        let range = |from: char, to: char| (from as u32, to as u32);
        assert_eq!(set("[b-da-c\\-]"), [range('-', '-'), range('a', 'd')]);
        assert_eq!(set("[]^-]"), [range('-', '-'), range(']', '^')]);
        assert_eq!(set("[^\\D]"), set("\\d"));
        assert_eq!(set("[^[:^digit:]]"), [range('0', '9')]);
        assert_eq!(set("[[:digit:]_\\x{e9}]"), [range('0', '9'), range('_', '_'), range('é', 'é')]);
        assert_eq!(set("(?i:[jk])"), [range('J', 'K'), range('j', 'k'), range('\u{212a}', '\u{212a}')]);
        for (from, to) in [('a', 'z'), ('A', 'K'), ('S', 'S'), ('_', '_')] {
            let all = Set::new(vec![range(from, to)]);
            // This one takes the way for all other characters.
            let with_other = Set::new(vec![range(from, to), range('\u{4e00}', '\u{4e00}')]).with_cases();
            assert_eq!(all.with_cases().0[..], with_other.0[..with_other.0.len() - 1]);
        }
        assert_eq!(set("(?i)ς"), [range('Σ', 'Σ'), range('ς', 'σ')]);
        assert_eq!(set("(?i:ı)"), [range('ı', 'ı')]);
        assert_eq!(set("."), [(0, 9), (11, LAST)]);
        assert_eq!(set("(?s:.)"), [(0, LAST)]);
        assert_eq!(set("\\101"), [range('A', 'A')]);
        assert_eq!(set("[^\\x00-\\x{10ffff}]"), []);
        let has = |pattern: &str, char: char| Set::new(set(pattern)).contains(char as u32);
        for (pattern, yes, no) in [
            ("\\w", "aZ_0éßжλ字か한٣ंª", " -.×÷«€😀"),
            ("\\W", " -.×÷€😀", "a_0éж"),
            ("\\d", "09٣४", "a²½"),
            ("\\s", " \t\n\u{b}\u{85}\u{a0}\u{2003}\u{3000}", "a\u{200b}"),
            ("[[:word:]]", "aZ_0", "éж٣"),
            ("[[:space:]]", " \u{b}", "\u{a0}"),
            ("[^\\w]", " €", "é"),
            ("[\\w-]", "é-", " "),
            ("\\pL", "aéжλ字", "0_ ٣"),
            ("\\PL", "0_ ٣", "aéж"),
            ("\\p{L}", "aéж", "0"),
            ("\\p{^L}", "0", "aéж"),
            ("\\P{^L}", "aéж", "0"),
            ("\\p{Greek}", "λΩ", "aж"),
            ("[\\p{Greek}\\p{Nd}x]", "λ7x", "aж"),
            ("\\p{Lu}", "AÉЖ", "aéж"),
            ("(?i:\\p{Lu})", "AÉЖaéж", "0字"),
            ("(?i:\\P{Lu})", "0字", "AÉЖaéж"),
            ("\\p{Zl}", "\u{2028}", " "),
            ("\\p{Any}", "a€", ""),
            ("\\p{Alphabetic}", "aж", "0"),
            // Also what isn't assigned, as the standard says. That's different in RE2.
            ("\\p{C}", "\0\u{e000}\u{378}", "a"),
        ] {
            yes.chars().for_each(|char| assert!(has(pattern, char), "{pattern} {char:?}"));
            no.chars().for_each(|char| assert!(!has(pattern, char), "{pattern} {char:?}"));
        }
        assert_eq!(set("\\p{Cs}"), []);
    }

    #[test]
    fn errors() {
        for pattern in [
            "(", ")", "a)", "[a", "[", "[]", "*", "a**", "a+*", "a{2}{3}", "(|*)", "a{1001}", "a{3,2}", "\\", "\\1", "(a)\\1", "\\p", "\\p{", "\\p{Foo}", "\\p{}", "\\pX", "[\\p{Foo}]", "\\p{^}", "\\C", "\\é", "[\\y]", "[\\m]", "\\q", "(?=a)", "(?<!a)", "(?P<>a)", "(?P<a", "(?i", "[b-a]", "[[:foo:]]",
            "\\x", "\\x{110000}", "\\xg",
        ] {
            assert!(parse(pattern, Flags::default()).is_err(), "{pattern}");
        }
        for pattern in ["", "a{", "a{,2}", "{", "}", "]", "a{b}", "()", "(?:)", "^*", "a|", "|", "(?i)", "\\Qa*\\E*", "\\_", "\\ ", "a{0}", "(?P<x>a)", "[a-]", "[-a]", "[\\]]", "\\0", "\\a"] {
            assert!(parse(pattern, Flags::default()).is_ok(), "{pattern}: {:?}", parse(pattern, Flags::default()));
        }
    }
}
