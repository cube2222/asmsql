//! Regular expressions, which become a kernel like other functions of text.
//!
//! ```text
//! pattern → parse.rs → Node (a tree) → program.rs → Program (a list of instructions) → generate.rs → code
//! ```
//!
//! The code tries one way to match after the other, in the order that the pattern gives, and goes back if one fails. For
//! patterns where that could take too long, it also remembers what has failed before. `check.rs` finds these.

mod check;
mod generate;
mod parse;
mod program;

use super::ConstantText;
use backend::Function;
use check::needs_bitmap;
use parse::{Flags, Node, Place};
use program::{At, Inst, Program};
use std::{collections::HashSet, fmt, mem::replace, ops::Range};

/// A pattern, and what to do with its matches.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Regex {
    pattern: String,
    program: Program,
    goal: Goal,
    /// Whether a match can only be at the start of a string.
    is_anchored: bool,
    /// If every match starts with a run of these bytes: a match is only possible where such a run starts.
    starts_with_run: Option<Box<[bool; 256]>>,
    has_bitmap: bool,
    needs: generate::Needs,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Goal {
    /// Whether there's one.
    Matches,
    /// What a group matches, or an empty string.
    Extract { group: usize },
    /// The string with something else in place of the first match, or of all of them.
    Replace { with: Vec<Part>, all: bool },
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
            Goal::Matches => vec![],
            Goal::Extract { group } => vec![*group],
            Goal::Replace { with, .. } => with.iter().filter_map(|part| if let Part::Group(group) = part { Some(*group) } else { None }).collect(),
        }
    }
}

/// Where the match and its groups start and end, by slot. `None` for groups that aren't part of it.
type Slots = Vec<Option<usize>>;

impl Regex {
    /// `regexp_matches`
    pub fn matches(pattern: &str, options: &str) -> Result<Regex, String> {
        let (node, _) = parse(pattern, options, false)?;
        Regex::new(pattern, &without_ends(node), Goal::Matches)
    }

    /// `regexp_extract`
    pub fn extract(pattern: &str, group: usize, options: &str) -> Result<Regex, String> {
        let (node, groups) = parse(pattern, options, false)?;
        if group > groups {
            return Err(format!("it doesn't have {group} groups"));
        }
        Regex::new(pattern, &node, Goal::Extract { group })
    }

    /// `regexp_replace`. In the replacement, `\1` stands for the first group and `\0` for all of the match.
    pub fn replace(pattern: &str, with: &str, options: &str) -> Result<Regex, String> {
        let (node, groups) = parse(pattern, options, true)?;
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
        Regex::new(pattern, &node, Goal::Replace { with: parts, all: options.contains('g') })
    }

    fn new(pattern: &str, node: &Node, goal: Goal) -> Result<Regex, String> {
        let program = Program::new(node, &goal.groups()).ok_or("it's too large")?;
        let start = first_step(&program, program.start);
        let is_anchored = matches!(program.insts[start], Inst::At { place: Place::Start, .. });
        let starts_with_run = match &program.insts[start] {
            Inst::Run { set, min: 1, max: None, .. } if generate::is_simple(set) => Some(Box::new(program::bytes_of(set))),
            _ => None,
        };
        let has_bitmap = needs_bitmap(&program, is_anchored, starts_with_run.is_some());
        let needs = generate::Needs::new(&program, has_bitmap);
        Ok(Regex { pattern: pattern.into(), program, goal, is_anchored, starts_with_run, has_bitmap, needs })
    }

    /// Two for each group up to the last one that's needed.
    fn slot_count(&self) -> usize {
        2 * self.goal.groups().into_iter().max().unwrap_or(0) + 2
    }

    pub fn is_condition(&self) -> bool {
        self.goal == Goal::Matches
    }

    /// Whether trying everything could take too long, so that the kernel remembers what has failed.
    pub fn has_bitmap(&self) -> bool {
        self.has_bitmap
    }

    pub fn generate(&self) -> Function {
        generate::kernel(self)
    }

    /// How much memory the kernel needs for strings with these lengths.
    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        let (mut strings, mut longest) = (0, 0);
        let size = |parts: &[Part], group: usize| parts.iter().map(|part| if let Part::Text(text) = part { text.bytes().len() } else { group }).sum::<usize>();
        for len in lens {
            longest = longest.max(len);
            strings += match &self.goal {
                Goal::Replace { with, all: false } => len + size(with, len),
                // Matches don't overlap, but there can be an empty one between all bytes.
                Goal::Replace { with, all: true } => 2 * len + size(with, 0) * (len + 1) + size(with, len),
                _ => 0,
            };
        }
        let (stack, bitmap) = self.needs.memory(longest);
        WorkSize { strings: strings + generate::COPY_SLACK, stack, bitmap }
    }

    pub fn memory(&self) -> Vec<Range<usize>> {
        let Goal::Replace { with, .. } = &self.goal else { return vec![] };
        with.iter().filter_map(|part| if let Part::Text(text) = part { Some(text.memory()) } else { None }).collect()
    }

    // ---- A simple version, for tests and constants ----

    pub fn apply(&self, text: &[u8]) -> i64 {
        self.find(text, 0).is_some() as i64
    }

    pub fn apply_text(&self, text: &[u8]) -> Vec<u8> {
        let of_group = |slots: &Slots, group: usize| slots[2 * group].zip(slots[2 * group + 1]).map_or(&[][..], |(start, end)| &text[start..end]);
        let (with, all) = match &self.goal {
            Goal::Matches => unreachable!("the result is a number"),
            Goal::Extract { group } => return self.find(text, 0).map_or(vec![], |slots| of_group(&slots, *group).to_vec()),
            Goal::Replace { with, all } => (with, *all),
        };
        let (mut result, mut at, mut last_end) = (vec![], 0, None);
        while let Some(slots) = self.find(text, at).filter(|_| all || last_end.is_none()) {
            let (start, end) = (slots[0].unwrap(), slots[1].unwrap());
            result.extend(&text[at..start]);
            if start == end && last_end == Some(end) {
                // An empty match right after another one doesn't count.
                if end == text.len() {
                    return result;
                }
                at = end + char_at(text, end).1;
                result.extend(&text[end..at]);
                continue;
            }
            for part in with {
                result.extend(match part {
                    Part::Text(text) => text.bytes(),
                    Part::Group(group) => of_group(&slots, *group),
                });
            }
            (at, last_end) = (end, Some(end));
        }
        result.extend(&text[at..]);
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
        let mut slots = vec![None; self.slot_count()];
        slots[0] = Some(start);
        let mut left = vec![(self.program.start, start, 0, slots)];
        while let Some((at, pos, count, mut slots)) = left.pop() {
            if !failed.insert((at, pos, count)) {
                continue;
            }
            match &self.program.insts[at] {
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
                Inst::At { place, next } => {
                    let is_word = |at: usize| text.get(at).is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
                    let is_word_end = (pos > 0 && is_word(pos - 1)) != is_word(pos);
                    let is_there = match place {
                        Place::Start => pos == 0,
                        Place::End => pos == text.len(),
                        Place::LineStart => pos == 0 || text[pos - 1] == b'\n',
                        Place::LineEnd => pos == text.len() || text[pos] == b'\n',
                        Place::WordEnd => is_word_end,
                        Place::NotWordEnd => !is_word_end,
                    };
                    if is_there {
                        left.push((*next, pos, 0, slots));
                    }
                }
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

/// The options are letters. `g` is only for replacing.
fn parse(pattern: &str, options: &str, replaces: bool) -> Result<(Node, usize), String> {
    let (mut flags, mut is_literal) = (Flags::default(), false);
    for option in options.chars() {
        match option {
            'i' => flags.ignores_case = true,
            'c' => flags.ignores_case = false,
            's' => flags.dot_is_any = true,
            // As in DuckDB, all of these mean that `.` doesn't stand for the end of a line.
            'm' | 'n' | 'p' => flags.dot_is_any = false,
            'l' => is_literal = true,
            'g' if replaces => {}
            ' ' | '\t' | '\n' => {}
            _ => return Err(format!("`{option}` isn't one of the options")),
        }
    }
    if is_literal { Ok((parse::literal(pattern, flags), 0)) } else { parse::parse(pattern, flags) }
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

impl fmt::Debug for Regex {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.goal {
            Goal::Matches => write!(f, "Matches({:?})", self.pattern),
            Goal::Extract { group } => write!(f, "Extract({:?}, {group})", self.pattern),
            Goal::Replace { with, all } => write!(f, "Replace{}({:?}, {with:?})", if *all { "All" } else { "" }, self.pattern),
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
        let has_bitmap = |pattern: &str| Regex::replace(pattern, "", "").unwrap().has_bitmap;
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
            let bytes = program::last_bytes(&Regex::extract(pattern, 0, "").unwrap().program)?;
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
