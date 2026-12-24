//! A pattern as a list of instructions, as plain data.
//!
//! They describe all ways to match a string, and in which order to try them. Each way goes from one instruction to the
//! next. If it comes to a [`Inst::Choice`], it takes the first option, and only comes back for the other one if that
//! leads nowhere. This gives the same match, and the same groups, as RE2.

use super::parse::{Node, Place, Set};
use std::fmt;

/// The position of an instruction.
pub type At = usize;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Inst {
    /// These bytes, each of them in a range.
    Bytes { bytes: Vec<ByteRange>, next: At },
    /// One character.
    Set { set: Set, next: At },
    /// Several characters from the same set in a row. If it's greedy, first as many as possible, and then fewer.
    Run { set: Set, min: usize, max: Option<usize>, greedy: bool, next: At },
    Choice { first: At, second: At },
    /// Writes down the position. Group `n` starts at slot `2 * n` and ends at the one after it.
    Slot { slot: usize, next: At },
    At { place: Place, next: At },
    /// Everything matches.
    End,
}

/// Bytes that are within a range once the bits in `fold` are set. That can make upper and lower case the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ByteRange {
    pub fold: u8,
    pub from: u8,
    pub to: u8,
}

impl ByteRange {
    fn only(byte: u8) -> ByteRange {
        ByteRange { fold: 0, from: byte, to: byte }
    }

    pub fn contains(self, byte: u8) -> bool {
        (self.from..=self.to).contains(&(byte | self.fold))
    }

    /// All characters of the set are like this, and none of the others.
    fn of(set: &Set) -> Option<Vec<ByteRange>> {
        if let [(from, to)] = set.0[..]
            && from == to
        {
            let mut bytes = [0; 4];
            let char = char::from_u32(from)?;
            return Some(char.encode_utf8(&mut bytes).bytes().map(ByteRange::only).collect());
        }
        let last = set.0.last()?.1;
        let range = [0, 0x20].into_iter().find_map(|fold| {
            let folded = |(from, to): (u32, u32)| (from as u8 | fold, to as u8 | fold);
            let range = ByteRange { fold, from: folded(set.0[0]).0, to: folded(*set.0.last()?).1 };
            (0..0x80).all(|byte| range.contains(byte) == set.contains(byte as u32)).then_some(range)
        });
        range.filter(|_| last < 0x80).map(|range| vec![range])
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Program {
    pub insts: Vec<Inst>,
    pub start: At,
}

/// Patterns with more instructions aren't supported. Repeating a group makes a copy of it each time.
const MOST: usize = 2000;

impl Program {
    /// Only writes down where these groups are. `None` if it's too large.
    pub fn new(node: &Node, groups: &[usize]) -> Option<Program> {
        let mut program = Program { insts: vec![Inst::End], start: 0 };
        let keeps = |number: usize| groups.contains(&number);
        program.start = program.add(node, 0, &keeps)?;
        program.merge_bytes();
        Some(program)
    }

    fn push(&mut self, inst: Inst) -> Option<At> {
        self.insts.push(inst);
        (self.insts.len() <= MOST).then(|| self.insts.len() - 1)
    }

    /// Adds a part of the pattern, and returns where it starts. `next` is what comes after it.
    fn add(&mut self, node: &Node, next: At, keeps: &dyn Fn(usize) -> bool) -> Option<At> {
        match node {
            Node::Set(set) => match ByteRange::of(set) {
                Some(bytes) => self.push(Inst::Bytes { bytes, next }),
                None => self.push(Inst::Set { set: set.clone(), next }),
            },
            Node::All(nodes) => nodes.iter().rev().try_fold(next, |next, node| self.add(node, next, keeps)),
            Node::Any(nodes) => {
                let (last, others) = nodes.split_last()?;
                let last = self.add(last, next, keeps)?;
                others.iter().rev().try_fold(last, |second, node| {
                    let first = self.add(node, next, keeps)?;
                    self.push(Inst::Choice { first, second })
                })
            }
            Node::Group { number, node } if keeps(*number) => {
                let end = self.push(Inst::Slot { slot: 2 * number + 1, next })?;
                let start = self.add(node, end, keeps)?;
                self.push(Inst::Slot { slot: 2 * number, next: start })
            }
            Node::Group { node, .. } => self.add(node, next, keeps),
            Node::At(place) => self.push(Inst::At { place: *place, next }),
            Node::Repeat { max: Some(0), .. } => Some(next),
            Node::Repeat { node, min, max, greedy } => self.add_repeated(node, *min, *max, *greedy, next, keeps),
        }
    }

    fn add_repeated(&mut self, node: &Node, min: usize, max: Option<usize>, greedy: bool, next: At, keeps: &dyn Fn(usize) -> bool) -> Option<At> {
        if let Node::Set(set) = node {
            let run = |min, max, next| Inst::Run { set: set.clone(), min, max, greedy, next };
            return match (min, max) {
                (1, Some(1)) => self.add(node, next, keeps),
                // These are compared at once.
                (_, Some(max)) if min == max && max <= 16 && ByteRange::of(set).is_some() => {
                    (0..max).try_fold(next, |next, _| self.add(node, next, keeps))
                }
                (0, Some(1)) => {
                    let one = self.add(node, next, keeps)?;
                    self.push(if greedy { Inst::Choice { first: one, second: next } } else { Inst::Choice { first: next, second: one } })
                }
                (2.., None) => {
                    let rest = self.push(run(0, None, next))?;
                    self.push(run(min, Some(min), rest))
                }
                _ => self.push(run(min, max, next)),
            };
        }
        let choice = |take: At, skip: At| if greedy { Inst::Choice { first: take, second: skip } } else { Inst::Choice { first: skip, second: take } };
        let Some(max) = max else {
            // Once, and then again as long as that works.
            let again = self.push(Inst::End)?;
            let once = self.add(node, again, keeps)?;
            self.insts[again] = choice(once, next);
            // If it's fine without any, that's a choice of its own. That's how RE2 does it for parts that can be empty.
            let start = match min {
                0 if self.can_be_empty(once, again) => self.push(choice(once, next))?,
                0 => again,
                _ => once,
            };
            return (1..min).try_fold(start, |next, _| self.add(node, next, keeps));
        };
        let optional = (min..max).try_fold(next, |after, _| {
            let once = self.add(node, after, keeps)?;
            self.push(choice(once, next))
        })?;
        (0..min).try_fold(optional, |next, _| self.add(node, next, keeps))
    }

    /// Whether there's a way between two instructions that doesn't need any character.
    pub fn can_be_empty(&self, from: At, to: At) -> bool {
        let (mut seen, mut left) = (vec![false; self.insts.len()], vec![from]);
        while let Some(at) = left.pop() {
            if at == to {
                return true;
            }
            if !std::mem::replace(&mut seen[at], true) && !self.insts[at].needs_character() {
                left.extend(self.insts[at].next());
            }
        }
        false
    }

    /// Puts bytes together that always come one after the other.
    fn merge_bytes(&mut self) {
        let mut uses = vec![0; self.insts.len()];
        uses[self.start] += 1;
        self.insts.iter().flat_map(Inst::next).for_each(|next| uses[next] += 1);
        // What comes next was added before, apart from loops, which start with something else.
        for at in 0..self.insts.len() {
            if let Inst::Bytes { bytes, next } = &self.insts[at]
                && let Inst::Bytes { bytes: more, next: after } = &self.insts[*next]
                && uses[*next] == 1
            {
                self.insts[at] = Inst::Bytes { bytes: [&bytes[..], more].concat(), next: *after };
            }
        }
    }

    /// Whether everything matches from here on, without looking at the string anymore.
    pub fn is_certain(&self, at: At) -> bool {
        match self.insts[at] {
            Inst::End => true,
            Inst::Slot { next, .. } => self.is_certain(next),
            _ => false,
        }
    }

    /// The characters that can come next. It can also be more than that, but never fewer.
    pub fn first(&self, at: At) -> First {
        let (mut chars, mut end) = (vec![], false);
        let (mut seen, mut left) = (vec![false; self.insts.len()], vec![at]);
        while let Some(at) = left.pop() {
            if std::mem::replace(&mut seen[at], true) {
                continue;
            }
            match &self.insts[at] {
                Inst::Bytes { bytes, .. } => chars.extend_from_slice(&chars_of(bytes)[0].0),
                Inst::Set { set, .. } => chars.extend_from_slice(&set.0),
                Inst::Run { set, min, next, .. } => {
                    chars.extend_from_slice(&set.0);
                    left.extend((*min == 0).then_some(*next));
                }
                Inst::At { place: Place::End, .. } => end = true,
                Inst::At { place: Place::LineEnd, .. } => {
                    end = true;
                    chars.push((b'\n' as u32, b'\n' as u32));
                }
                Inst::End => return First { chars: Set::all(), end: true },
                inst => left.extend(inst.next()),
            }
        }
        First { chars: Set::new(chars), end }
    }
}

/// What the last byte of the string can be if there's a match. `None` if a match can end before the string does, or be empty.
/// It can also be more bytes than that, but never fewer.
pub fn last_bytes(program: &Program) -> Option<[bool; 256]> {
    #[derive(Clone, Copy, PartialEq)]
    struct Last {
        bytes: [bool; 256],
        /// Whether there wasn't any byte so far.
        start: bool,
    }
    impl Default for Last {
        fn default() -> Self {
            Last { bytes: [false; 256], start: false }
        }
    }
    let add = |last: &mut Last, bytes: &[bool; 256]| last.bytes.iter_mut().zip(bytes).for_each(|(all, byte)| *all |= byte);
    // The last byte before each instruction, on all ways to it. And whether there's a way that hasn't checked for the end of the
    // string since then.
    let mut before = vec![(Last::default(), false); program.insts.len()];
    before[program.start] = (Last { start: true, ..Last::default() }, true);
    let mut left = vec![program.start];
    while let Some(at) = left.pop() {
        let (mut last, mut is_unclear) = before[at];
        let inst = &program.insts[at];
        match inst {
            Inst::Bytes { bytes, .. } => {
                let range = bytes.last()?;
                (last, is_unclear) = (Last { bytes: std::array::from_fn(|byte| range.contains(byte as u8)), start: false }, true);
            }
            Inst::Set { set, .. } | Inst::Run { set, .. } => {
                if !matches!(inst, Inst::Run { min: 0, .. }) {
                    last = Last::default();
                }
                add(&mut last, &bytes_of(set));
                // Characters that aren't ASCII end with another byte than they start with.
                if last.bytes[0x80..].contains(&true) {
                    last.bytes[0x80..].fill(true);
                }
                is_unclear = true;
            }
            Inst::At { place: Place::End, .. } => is_unclear = false,
            _ => {}
        }
        for next in inst.next() {
            let (mut all, was_unclear) = before[next];
            add(&mut all, &last.bytes);
            all.start |= last.start;
            let new = (all, was_unclear || is_unclear);
            if new != before[next] {
                before[next] = new;
                left.push(next);
            }
        }
    }
    let end = program.insts.iter().position(|inst| *inst == Inst::End)?;
    let (last, is_unclear) = before[end];
    (!is_unclear && !last.start).then_some(last.bytes)
}

impl Inst {
    pub fn needs_character(&self) -> bool {
        matches!(self, Inst::Bytes { .. } | Inst::Set { .. } | Inst::Run { min: 1.., .. })
    }

    /// What can come after it.
    pub fn next(&self) -> Vec<At> {
        match self {
            Inst::Choice { first, second } => vec![*first, *second],
            Inst::Bytes { next, .. } | Inst::Set { next, .. } | Inst::Run { next, .. } | Inst::Slot { next, .. } | Inst::At { next, .. } => vec![*next],
            Inst::End => vec![],
        }
    }
}

/// Which characters can be the next one, and whether the string can also be over.
#[derive(Clone, PartialEq)]
pub struct First {
    pub chars: Set,
    pub end: bool,
}

impl First {
    pub fn bytes(&self) -> [bool; 256] {
        bytes_of(&self.chars)
    }

    pub fn overlaps(&self, other: &First) -> bool {
        self.end && other.end || self.chars.overlaps(&other.chars)
    }
}

/// What each character of these bytes can be.
pub fn chars_of(bytes: &[ByteRange]) -> Vec<Set> {
    let (mut chars, mut at) = (vec![], 0);
    while at < bytes.len() {
        let len = match bytes[at].from {
            0..0x80 => 1,
            0xf0.. => 4,
            0xe0.. => 3,
            _ => 2,
        };
        chars.push(if len == 1 {
            Set::new((0..0x80).filter(|byte| bytes[at].contains(*byte)).map(|byte| (byte as u32, byte as u32)).collect())
        } else {
            let text: Vec<u8> = bytes[at..at + len].iter().map(|byte| byte.from).collect();
            Set::new(std::str::from_utf8(&text).expect("it's from a pattern").chars().map(|char| (char as u32, char as u32)).collect())
        });
        at += len;
    }
    chars
}

/// The first bytes of the characters in a set.
pub fn bytes_of(set: &Set) -> [bool; 256] {
    let mut bytes = [false; 256];
    // The characters whose first byte is the same are in these steps.
    for (from, to, step) in [(0, 0x7f, 1), (0x80, 0x7ff, 1 << 6), (0x800, 0xffff, 1 << 12), (0x10000, 0x10ffff, 1 << 18)] {
        for start in (from / step * step..=to).step_by(step as usize) {
            let (first, last) = (start.max(from), (start + step - 1).min(to));
            if set.has_any(first, last) {
                let byte = match step {
                    1 => start,
                    64 => 0xc0 | start >> 6,
                    4096 => 0xe0 | start >> 12,
                    _ => 0xf0 | start >> 18,
                };
                bytes[byte as usize] = true;
            }
        }
    }
    // Text that isn't valid can have the others.
    if !set.0.is_empty() && (0xc2..0xf5).all(|byte| bytes[byte]) {
        bytes[0x80..].fill(true);
    }
    bytes
}

impl fmt::Debug for Program {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "from {}", self.start)?;
        self.insts.iter().enumerate().try_for_each(|(at, inst)| write!(f, "\n    {at}: {inst:?}"))
    }
}
