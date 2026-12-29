//! Regular expressions, which become a kernel like other functions of text.
//!
//! ```text
//! pattern → parse.rs → Node (a tree) → program.rs → Program (a list of instructions) → generate.rs → code
//! ```
//!
//! If the pattern has classes such as `\w`, there are two versions. In the first one, all classes only have ASCII, which is faster.
//! If it comes to a byte that isn't, it stops, and the other version does that string.
//!
//! The code tries one way to match after the other, in the order that the pattern gives, and goes back if one fails. For
//! patterns where that could take too long, it also remembers what has failed before. `check.rs` finds these.

mod calculated;
mod check;
mod generate;
mod parse;
mod program;
mod run;
mod similar;
mod table;

use super::ConstantText;
use crate::Type;
pub use calculated::CalculatedRegex;
pub(super) use generate::members;
pub use run::{Buffers as RegexBuffers, Interpreter};
use backend::Function;
use check::needs_bitmap;
use parse::{Flags, Node, Place, Set, WORD};
use program::{At, Inst, Program};
use std::{collections::HashSet, fmt, mem::replace, ops::Range};
use table::Table;

/// A pattern, and what to do with its matches.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Regex {
    pattern: String,
    goal: Goal,
    all: Version,
    /// For strings where it only looks at ASCII, if that makes a difference.
    ascii: Option<Version>,
}

/// A program, and what's special about it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Version {
    program: Program,
    /// Whether a match can only be at the start of a string.
    is_anchored: bool,
    /// If every match starts with a run of these characters: a match is only possible where such a run starts.
    starts_with_run: Option<Set>,
    has_bitmap: bool,
    needs: generate::Needs,
    /// For the sets where it takes more than the first byte to tell whether a character is in there.
    tables: Vec<(Set, Table)>,
    /// In the version for ASCII, those that have more characters in the other one, and whether a match can start with such.
    reduced: Vec<Set>,
    starts_with_others: bool,
}

impl Version {
    /// `None` if it's too large. `has_words` is whether words have more than ASCII.
    fn new(node: &Node, groups: &[usize], has_words: bool) -> Option<Version> {
        let program = Program::new(node, groups)?;
        let start = first_step(&program, program.start);
        let is_anchored = matches!(program.insts[start], Inst::At { place: Place::Start, .. });
        let starts_with_run = match &program.insts[start] {
            Inst::Run { set, min: 1, max: None, .. } => Some(set.clone()),
            _ => None,
        };
        let has_bitmap = needs_bitmap(&program, is_anchored, starts_with_run.is_some());
        let needs = generate::Needs::new(&program, has_bitmap);
        let sets = program.insts.iter().filter_map(|inst| match inst {
            Inst::Set { set, .. } | Inst::Run { set, .. } => Some(set),
            Inst::At { place: Place::WordEnd | Place::NotWordEnd, .. } if has_words => Some(&*WORD),
            _ => None,
        });
        let mut tables: Vec<(Set, Table)> = vec![];
        for set in sets.filter(|set| !generate::is_simple(set)) {
            if tables.iter().all(|(other, _)| other != set) {
                tables.push((set.clone(), Table::new(set)));
            }
        }
        Some(Version { program, is_anchored, starts_with_run, has_bitmap, needs, tables, reduced: vec![], starts_with_others: false })
    }

    fn table(&self, set: &Set) -> Option<&Table> {
        self.tables.iter().find(|(other, _)| other == set).map(|(_, table)| table)
    }
}

/// Bytes that no valid text has. This one is between parts of a result.
pub const SEPARATOR: u8 = 0xff;
/// In place of a group that isn't a part of the match.
pub const MISSING: u8 = 0xfe;
/// In place of the groups if there's no match.
pub const NO_MATCH: u8 = 0xfd;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Goal {
    /// Whether there's one.
    Matches,
    /// What a group matches. If there's nothing, that's an empty string, or [`MISSING`] if it has to be clear.
    Extract { group: usize, is_marked: bool },
    /// What these groups match, with a [`SEPARATOR`] between them, and [`MISSING`] for those that aren't part of a match. That's for the first match or for all of them, one after the
    /// other. If there's none, it's [`NO_MATCH`].
    Captures { groups: Vec<usize>, all: bool },
    /// How many there are, one after the other.
    Count,
    /// The string with something else in place of the matches.
    Replace { with: Vec<Part>, which: Which },
}

/// The matches that are replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Which {
    First,
    All,
    /// The ones that split a string, which are all but empty ones at its start and its end.
    Separators,
}

/// Something that takes the place of a match.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Part {
    Text(ConstantText),
    Group(usize),
}

impl Goal {
    /// The groups that it needs. 0 is the whole match.
    fn groups(&self) -> Vec<usize> {
        match self {
            Goal::Matches | Goal::Count => vec![],
            Goal::Extract { group, .. } => vec![*group],
            Goal::Captures { groups, .. } => groups.clone(),
            Goal::Replace { with, .. } => with.iter().filter_map(|part| if let Part::Group(group) = part { Some(*group) } else { None }).collect(),
        }
    }

    /// Two for each group up to the last one that's needed.
    fn slot_count(&self) -> usize {
        2 * self.groups().into_iter().max().unwrap_or(0) + 2
    }
}

/// How to read a pattern, and which of its matches count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Options {
    flags: Flags,
    /// Whether the pattern only stands for itself.
    is_literal: bool,
    /// Whether all matches are replaced, and not only the first one.
    all: bool,
}

impl Options {
    /// Each one is a letter. `g` is only for replacing.
    fn new(options: &str, replaces: bool) -> Result<Options, String> {
        let mut all = Options::default();
        for option in options.chars() {
            match option {
                'i' => all.flags.ignores_case = true,
                'c' => all.flags.ignores_case = false,
                's' => all.flags.dot_is_any = true,
                // As in DuckDB, all of these mean that `.` doesn't stand for the end of a line.
                'm' | 'n' | 'p' => all.flags.dot_is_any = false,
                'l' => all.is_literal = true,
                'g' if replaces => all.all = true,
                ' ' | '\t' | '\n' => {}
                _ => return Err(format!("`{option}` isn't one of the options")),
            }
        }
        Ok(all)
    }
}

/// The tree of a pattern, and how many groups it has.
fn parse(pattern: &str, options: Options) -> Result<(Node, usize), String> {
    if options.is_literal { Ok((parse::literal(pattern, options.flags), 0)) } else { parse::parse(pattern, options.flags) }
}

/// What takes the place of a match. In it, `\1` stands for the first group and `\0` for all of the match.
fn parts(with: &str, groups: usize) -> Result<Vec<Part>, String> {
    let (mut parts, mut text, mut chars) = (vec![], String::new(), with.chars());
    while let Some(char) = chars.next() {
        let group = match char {
            '\\' => match chars.next() {
                Some('\\') => None,
                Some(digit) if digit.is_ascii_digit() => Some(digit as usize - '0' as usize),
                _ => return Err("in the replacement, a `\\` needs a digit or another `\\` after it".into()),
            },
            _ => None,
        };
        let Some(group) = group else {
            text.push(char);
            continue;
        };
        if group > groups {
            return Err(format!("the replacement needs {group} groups, and there are {groups}"));
        }
        parts.extend((!text.is_empty()).then(|| Part::Text(ConstantText::new(replace(&mut text, String::new()).as_bytes()))));
        parts.push(Part::Group(group));
    }
    parts.extend((!text.is_empty()).then(|| Part::Text(ConstantText::new(text.as_bytes()))));
    Ok(parts)
}

/// Where the match and its groups start and end, by slot. `None` for groups that aren't part of it.
type Slots = Vec<Option<usize>>;

impl Regex {
    /// `regexp_matches`
    pub fn matches(pattern: &str, options: &str) -> Result<Regex, String> {
        let (node, _) = parse(pattern, Options::new(options, false)?)?;
        Regex::new(pattern, &without_ends(node), Goal::Matches)
    }

    /// `regexp_extract`
    pub fn extract(pattern: &str, group: usize, options: &str) -> Result<Regex, String> {
        let (node, groups) = parse(pattern, Options::new(options, false)?)?;
        if group > groups {
            return Err(format!("it doesn't have {group} groups"));
        }
        Regex::new(pattern, &node, Goal::Extract { group, is_marked: false })
    }

    /// For `regexp_extract_all`: what a group matches in each of the matches, see [`Goal::Captures`].
    pub fn extract_all(pattern: &str, group: usize, options: &str) -> Result<Regex, String> {
        let (node, groups) = parse(pattern, Options::new(options, false)?)?;
        if group > groups {
            return Err(format!("it doesn't have {group} groups"));
        }
        Regex::new(pattern, &node, Goal::Captures { groups: vec![group], all: true })
    }

    /// How many groups a pattern has.
    pub fn groups(pattern: &str, options: &str) -> Result<usize, String> {
        parse(pattern, Options::new(options, false)?).map(|(_, groups)| groups)
    }

    /// `regexp_replace`
    pub fn replace(pattern: &str, with: &str, options: &str) -> Result<Regex, String> {
        let options = Options::new(options, true)?;
        let (node, groups) = parse(pattern, options)?;
        Regex::new(pattern, &node, Goal::Replace { with: parts(with, groups)?, which: if options.all { Which::All } else { Which::First } })
    }

    /// `regexp_count`
    pub fn count(pattern: &str, options: &str) -> Result<Regex, String> {
        let (node, _) = parse(pattern, Options::new(options, false)?)?;
        Regex::new(pattern, &node, Goal::Count)
    }

    /// For `regexp_split_to_array`: puts the byte [`SEPARATOR`] between the parts, in place of what matches there.
    pub fn separate(pattern: &str, options: &str) -> Result<Regex, String> {
        let (node, _) = parse(pattern, Options::new(options, false)?)?;
        Regex::new(pattern, &node, Goal::Replace { with: vec![Part::Text(ConstantText::new(&[SEPARATOR]))], which: Which::Separators })
    }

    fn new(pattern: &str, node: &Node, goal: Goal) -> Result<Regex, String> {
        let groups = goal.groups();
        let all = Version::new(node, &groups, true).ok_or("it's too large")?;
        let mut ascii = None;
        if !all.tables.is_empty() {
            let mut reduced = vec![];
            let node = only_ascii(node, &mut reduced);
            let starts_with_others = all.program.first(all.program.start).chars.has_any(0x80, char::MAX as u32);
            ascii = Version::new(&node, &groups, false).map(|version| Version { reduced, starts_with_others, ..version });
        }
        Ok(Regex { pattern: pattern.into(), goal, all, ascii })
    }

    pub fn is_condition(&self) -> bool {
        self.goal == Goal::Matches
    }

    pub fn ty(&self) -> Type {
        match self.goal {
            Goal::Matches => Type::Boolean,
            Goal::Count => Type::Int64,
            Goal::Extract { .. } | Goal::Captures { .. } | Goal::Replace { .. } => Type::Text,
        }
    }

    /// Whether trying everything could take too long, so that the kernel remembers what has failed.
    pub fn has_bitmap(&self) -> bool {
        [Some(&self.all), self.ascii.as_ref()].into_iter().flatten().any(|version| version.has_bitmap)
    }

    pub fn generate(&self) -> Function {
        generate::kernel(self, self.ascii.as_ref().unwrap_or(&self.all), self.ascii.is_some())
    }

    pub fn generate_other(&self) -> Option<Function> {
        self.ascii.as_ref().map(|_| generate::kernel(self, &self.all, false))
    }

    /// How much memory the kernel needs for strings with these lengths.
    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        let (mut strings, mut longest) = (0, 0);
        let size = |parts: &[Part], group: usize| parts.iter().map(|part| if let Part::Text(text) = part { text.bytes().len() } else { group }).sum::<usize>();
        for len in lens {
            longest = longest.max(len);
            strings += match &self.goal {
                Goal::Replace { with, which: Which::First } => len + size(with, len),
                // Two bytes for each group are enough for what comes before and in place of it.
                Goal::Captures { groups, all: false } => (len + 2) * groups.len(),
                Goal::Captures { groups, all: true } => (len + 2 * (len + 1)) * groups.len(),
                // Matches don't overlap, but there can be an empty one between all bytes.
                Goal::Replace { with, which: Which::All | Which::Separators } => 2 * len + size(with, 0) * (len + 1) + size(with, len),
                _ => 0,
            };
        }
        let [all, ascii] = [&self.all, self.ascii.as_ref().unwrap_or(&self.all)].map(|version| version.needs.memory(longest));
        let (stack, bitmap) = (all.0.max(ascii.0), all.1.max(ascii.1));
        WorkSize { strings: strings + generate::COPY_SLACK, stack, bitmap }
    }

    pub fn memory(&self) -> Vec<Range<usize>> {
        let parts = if let Goal::Replace { with, .. } = &self.goal { &with[..] } else { &[] };
        let texts = parts.iter().filter_map(|part| if let Part::Text(text) = part { Some(text.memory()) } else { None });
        texts.chain(self.all.tables.iter().map(|(_, table)| table.memory())).collect()
    }

    // ---- A simple version, for tests and constants ----

    pub fn apply(&self, text: &[u8]) -> i64 {
        match self.goal {
            Goal::Count => run::all_matches(text, Which::All, &mut |from| self.find(text, from), &mut |_, _| {}).0 as i64,
            _ => self.find(text, 0).is_some() as i64,
        }
    }

    pub fn apply_text(&self, text: &[u8]) -> Vec<u8> {
        let mut result = vec![];
        self.goal.apply(text, &mut |from| self.find(text, from), &mut result);
        result
    }

    /// The first match that starts at a position or later.
    fn find(&self, text: &[u8], from: usize) -> Option<Slots> {
        let mut failed = HashSet::new();
        let mut start = from;
        loop {
            if let Some(slots) = self.find_at(text, start, &mut failed) {
                return Some(slots);
            }
            if start == text.len() {
                return None;
            }
            start += char_at(text, start).1;
        }
    }

    /// `failed` has the instruction, the position, and for a run how many characters it has so far. If it comes to the same
    /// place again, it gives up on that way, even if nothing has failed there yet. That's how RE2 ends loops that don't get
    /// any further.
    fn find_at(&self, text: &[u8], start: usize, failed: &mut HashSet<(At, usize, usize)>) -> Option<Slots> {
        let mut slots = vec![None; self.goal.slot_count()];
        slots[0] = Some(start);
        let mut left = vec![(self.all.program.start, start, 0, slots)];
        while let Some((at, pos, count, mut slots)) = left.pop() {
            if !failed.insert((at, pos, count)) {
                continue;
            }
            match &self.all.program.insts[at] {
                Inst::End => {
                    slots[1] = Some(pos);
                    return Some(slots);
                }
                Inst::Bytes { bytes, next } => {
                    if text.len() - pos >= bytes.len() && bytes.iter().zip(&text[pos..]).all(|(range, byte)| range.contains(*byte)) {
                        left.push((*next, pos + bytes.len(), 0, slots));
                    }
                }
                Inst::Set { set, next } => {
                    if pos < text.len() && set.contains(char_at(text, pos).0) {
                        left.push((*next, pos + char_at(text, pos).1, 0, slots));
                    }
                }
                Inst::Run { set, min, max, greedy, next } => {
                    let more = (pos < text.len() && max.is_none_or(|max| count < max) && set.contains(char_at(text, pos).0)).then(|| {
                        // Without an end, only the minimum matters.
                        let count = if max.is_some() { count + 1 } else { (count + 1).min(*min) };
                        (at, pos + char_at(text, pos).1, count, slots.clone())
                    });
                    let done = (count >= *min).then_some((*next, pos, 0, slots));
                    left.extend(if *greedy { [done, more] } else { [more, done] }.into_iter().flatten());
                }
                Inst::Choice { first, second } => left.extend([(*second, pos, 0, slots.clone()), (*first, pos, 0, slots)]),
                Inst::Slot { slot, next } => {
                    slots[*slot] = Some(pos);
                    left.push((*next, pos, 0, slots));
                }
                Inst::At { place, next } => left.extend(run::is_at(text, pos, *place).then_some((*next, pos, 0, slots))),
            }
        }
        None
    }
}

/// How much memory a kernel needs in each part of its [`TextWork`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WorkSize {
    pub strings: usize,
    pub stack: usize,
    pub bitmap: usize,
}

/// Leaves out what makes no difference for whether there's a match: groups, and repeating what comes first or last more
/// often than necessary.
fn without_ends(node: Node) -> Node {
    fn flat(node: Node, into: &mut Vec<Node>) {
        match node {
            Node::All(nodes) => nodes.into_iter().for_each(|node| flat(node, into)),
            Node::Group { node, .. } => flat(*node, into),
            node => into.push(node),
        }
    }
    let mut nodes = vec![];
    flat(node, &mut nodes);
    let ends = if nodes.len() > 1 { vec![0, nodes.len() - 1] } else { vec![0] };
    for end in ends {
        if let Some(Node::Repeat { min, max, .. }) = nodes.get_mut(end) {
            *max = Some(*min);
        }
    }
    let is_nothing = |node: &Node| matches!(node, Node::Repeat { max: Some(0), .. });
    let count = nodes.len();
    nodes.retain(|node| !is_nothing(node));
    // Then others are at the ends.
    if nodes.len() < count { without_ends(Node::All(nodes)) } else { Node::All(nodes) }
}

/// The same without any other characters. `reduced` gets the sets that had such, as they are now.
fn only_ascii(node: &Node, reduced: &mut Vec<Set>) -> Node {
    match node {
        Node::Set(set) => {
            let ascii = set.ascii();
            if ascii != *set {
                reduced.push(ascii.clone());
            }
            Node::Set(ascii)
        }
        Node::All(nodes) => Node::All(nodes.iter().map(|node| only_ascii(node, reduced)).collect()),
        Node::Any(nodes) => Node::Any(nodes.iter().map(|node| only_ascii(node, reduced)).collect()),
        Node::Repeat { node, min, max, greedy } => Node::Repeat { node: Box::new(only_ascii(node, reduced)), min: *min, max: *max, greedy: *greedy },
        Node::Group { number, node } => Node::Group { number: *number, node: Box::new(only_ascii(node, reduced)) },
        Node::At(place) => Node::At(*place),
    }
}

/// The first instruction that doesn't only write down where it is.
fn first_step(program: &Program, at: At) -> At {
    if let Inst::Slot { next, .. } = program.insts[at] { first_step(program, next) } else { at }
}

/// The character at a position, and how many bytes it has. Bytes that aren't valid have a single one, and a number that means
/// that.
fn char_at(text: &[u8], at: usize) -> (u32, usize) {
    let len = match text[at] {
        0..0x80 => return (text[at] as u32, 1),
        0xf0.. => 4,
        0xe0.. => 3,
        _ => 2,
    };
    let char = text.get(at..at + len).and_then(|bytes| std::str::from_utf8(bytes).ok()).and_then(|char| char.chars().next());
    char.map_or((char::REPLACEMENT_CHARACTER as u32, 1), |char| (char as u32, len))
}

impl Regex {
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
}

impl fmt::Debug for Regex {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.goal {
            Goal::Matches => write!(f, "Matches({:?})", self.pattern),
            Goal::Extract { group, is_marked } => write!(f, "Extract({:?}, {group}{})", self.pattern, if *is_marked { ", marked" } else { "" }),
            Goal::Captures { groups, all } => write!(f, "Captures({:?}, {groups:?}{})", self.pattern, if *all { ", all" } else { "" }),
            Goal::Count => write!(f, "Count({:?})", self.pattern),
            Goal::Replace { with, which: Which::First } => write!(f, "Replace({:?}, {with:?})", self.pattern),
            Goal::Replace { with, which: Which::All } => write!(f, "ReplaceAll({:?}, {with:?})", self.pattern),
            Goal::Replace { with, which: Which::Separators } => write!(f, "ReplaceSeparators({:?}, {with:?})", self.pattern),
        }
    }
}

impl fmt::Debug for Part {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Part::Text(text) => write!(f, "{text:?}"),
            Part::Group(group) => write!(f, "group {group}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmaps() {
        let has_bitmap = |pattern: &str| Regex::replace(pattern, "", "").unwrap().has_bitmap();
        let fast = [
            "^https?://(?:www\\.)?([^/]+)/.*$", "foo|bar|baz", "[0-9]{4}-[0-9]{2}", "[?&]text=([^&]*)", "\\s+", "^([^ ]+) ", "([a-z]+)@", "(?i)word", "x*", "^(?:ab)+$", "^([0-9]{3},)+x",
        ];
        fast.iter().for_each(|pattern| assert!(!has_bitmap(pattern), "{pattern}"));
        let risky = [
            "(a+)+$", "(a*)*b", "(a|a)*b", "(a|ab)*c", "(.*)(.*)(.*)x", ".*.*.*x", "(a?){40}a{40}", "(|a)*b", "a.*b", "(\\w+\\s?)*$", "([a-z]+)*[0-9]", "^(.*?,){11}P", "^(a+)+$", "^(a|ab)*c", "^(a|a)*b",
        ];
        risky.iter().for_each(|pattern| assert!(has_bitmap(pattern), "{pattern}"));
    }

    #[test]
    fn last_bytes() {
        let last = |pattern: &str| {
            let bytes = program::last_bytes(&Regex::extract(pattern, 0, "").unwrap().all.program)?;
            Some((0..=255u8).filter(|byte| bytes[*byte as usize]).map(|byte| if byte < 0x80 { byte as char } else { '€' }).collect::<HashSet<_>>())
        };
        for (pattern, expected) in [
            ("(a+)+$", "a"), ("(\\w+ )+GET$", "T"), ("a$|bc?$", "abc"), ("(a|b*c)$", "ac"), ("(?:a$)", "a"), ("a[bé]$", "b€"), ("x[ab]*$", "xab"), ("(?i)k$", "kK€"),
        ] {
            assert_eq!(last(pattern), Some(expected.chars().collect()), "{pattern}");
        }
        ["a", "a*$", "$", "a|b$", "(a$)?", "(?m:a$)", "a$b", "a$(b|)", "(a$|b)"].iter().for_each(|pattern| assert_eq!(last(pattern), None, "{pattern}"));
    }
}
