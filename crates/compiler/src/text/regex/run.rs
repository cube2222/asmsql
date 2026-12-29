//! Runs the program of a pattern as it is, for patterns that don't come often enough to pay for code of their own.
//!
//! It tries the same ways in the same order as the code would, one after the other. For each instruction and each place in the string, it remembers whether it was
//! there already, so it never does anything twice. That's only fast for short strings.

use super::{Goal, MISSING, NO_MATCH, Part, SEPARATOR, Set, Slots, WORD, Which, char_at, parse::Place, program::{At, Inst, Program}};

/// A pattern that's ready to run.
#[derive(Debug)]
pub struct Interpreter {
    program: Program,
    goal: Goal,
    /// Two for each group up to the last one that's needed.
    slots: usize,
}

/// Memory that every run needs.
#[derive(Debug, Default)]
pub struct Buffers {
    left: Vec<Way>,
    /// Two bits for each instruction and each place in the string: whether it was there, and whether a run was there that could have ended.
    seen: Vec<u64>,
    slots: Vec<Option<usize>>,
    /// How many steps all runs together took so far, each of which is about as much work as an instruction or a character.
    pub steps: usize,
}

/// What to do if the current way leads nowhere.
#[derive(Debug)]
enum Way {
    /// Goes on somewhere else.
    From { at: At, pos: usize },
    /// Ends a run earlier, but not before `least`.
    Shorter { next: At, least: usize, end: usize },
    /// Makes it longer.
    Longer { run: At, end: usize, count: usize },
    /// Forgets what this way has written down.
    Undo { slot: usize, before: Option<usize> },
}

impl Buffers {
    /// Whether this is the first time.
    fn is_new(&mut self, place: usize) -> bool {
        let (word, bit) = (&mut self.seen[place / 64], 1 << (place % 64));
        let is_new = *word & bit == 0;
        *word |= bit;
        is_new
    }
}

impl Interpreter {
    pub(super) fn new(program: Program, goal: Goal) -> Interpreter {
        Interpreter { slots: goal.slot_count(), program, goal }
    }

    /// About how many bytes it takes.
    pub fn size(&self) -> usize {
        size_of::<Self>() + self.program.insts.len() * size_of::<Inst>()
    }

    /// Whether a string of this length probably takes longer than generating code. Before each search, the memory for what was seen has to be cleared.
    pub fn is_slow(&self, len: usize) -> bool {
        len > 4000 || self.program.insts.len() * (len + 1) > 1 << 19
    }

    /// Whether there's a match.
    pub fn matches(&self, text: &[u8], buffers: &mut Buffers) -> bool {
        self.find(text, 0, buffers)
    }

    /// The string that's made from the matches, for all other goals.
    pub fn text(&self, text: &[u8], buffers: &mut Buffers, result: &mut Vec<u8>) {
        self.goal.apply(text, &mut |from| self.find(text, from, buffers).then(|| buffers.slots.clone()), result);
    }

    /// Finds the first match that starts at a place or later, and writes down where it and its groups are.
    fn find(&self, text: &[u8], from: usize, buffers: &mut Buffers) -> bool {
        buffers.seen.clear();
        buffers.seen.resize((2 * self.program.insts.len() * (text.len() + 1)).div_ceil(64), 0);
        // Most places can be ruled out by their first byte.
        let mut first = self.program.start;
        while let Inst::Slot { next, .. } = self.program.insts[first] {
            first = next;
        }
        let first = if let Inst::Bytes { bytes, .. } = &self.program.insts[first] { Some(bytes[0]) } else { None };
        let mut start = from;
        loop {
            buffers.steps += 1;
            if first.is_none_or(|first| text.get(start).is_some_and(|byte| first.contains(*byte))) && self.find_at(text, start, buffers) {
                return true;
            }
            if start >= text.len() {
                return false;
            }
            start += char_at(text, start).1;
        }
    }

    fn find_at(&self, text: &[u8], start: usize, buffers: &mut Buffers) -> bool {
        let insts = &self.program.insts;
        // Where the bits of an instruction are for a place.
        let place = |at: At, pos: usize| 2 * (at * (text.len() + 1) + pos);
        // The place after the next character, if that's in the set.
        let after = |set: &Set, pos: usize| (pos < text.len()).then(|| char_at(text, pos)).filter(|(char, _)| set.contains(*char)).map(|(_, size)| pos + size);
        // For a run that can go on forever, it makes no difference how long it is so far, once it's long enough. Without a minimum, that's also how it starts.
        let in_run = |run: At, min: usize, pos: usize| place(run, pos) + (min > 0) as usize;
        buffers.left.clear();
        buffers.slots.clear();
        buffers.slots.resize(self.slots, None);
        buffers.slots[0] = Some(start);
        let mut now = Some((self.program.start, start));
        loop {
            buffers.steps += 1;
            let Some((at, pos)) = now else {
                now = match buffers.left.pop() {
                    None => return false,
                    Some(Way::From { at, pos }) => Some((at, pos)),
                    Some(Way::Undo { slot, before }) => {
                        buffers.slots[slot] = before;
                        continue;
                    }
                    Some(Way::Shorter { next, least, end }) => {
                        let end = (least..end).rev().find(|pos| text[*pos] & 0xc0 != 0x80).unwrap_or(least);
                        if end > least {
                            buffers.left.push(Way::Shorter { next, least, end });
                        }
                        Some((next, end))
                    }
                    Some(Way::Longer { run, end, count }) => {
                        let Inst::Run { set, min, max, next, .. } = &insts[run] else { unreachable!("it's one") };
                        let end = if max.is_none_or(|max| count < max) { after(set, end) } else { None };
                        let end = end.filter(|end| max.is_some() || buffers.is_new(in_run(run, *min, *end)));
                        if let Some(end) = end {
                            buffers.left.push(Way::Longer { run, end, count: count + 1 });
                        }
                        end.map(|end| (*next, end))
                    }
                };
                continue;
            };
            if !buffers.is_new(place(at, pos)) {
                now = None;
                continue;
            }
            now = match &insts[at] {
                Inst::End => {
                    buffers.slots[1] = Some(pos);
                    return true;
                }
                Inst::Bytes { bytes, next } => {
                    let is_there = text.len() - pos >= bytes.len() && bytes.iter().zip(&text[pos..]).all(|(range, byte)| range.contains(*byte));
                    is_there.then_some((*next, pos + bytes.len()))
                }
                Inst::Set { set, next } => after(set, pos).map(|pos| (*next, pos)),
                Inst::Run { set, min, max, greedy, next } => {
                    let least = (0..*min).try_fold(pos, |pos, _| after(set, pos));
                    let least = least.filter(|least| *min == 0 || max.is_some() || buffers.is_new(in_run(at, *min, *least)));
                    if let (Some(least), true) = (least, *greedy) {
                        let (mut end, mut count) = (least, *min);
                        while max.is_none_or(|max| count < max)
                            && let Some(longer) = after(set, end)
                            && (max.is_some() || buffers.is_new(in_run(at, *min, longer)))
                        {
                            (end, count) = (longer, count + 1);
                        }
                        if end > least {
                            buffers.left.push(Way::Shorter { next: *next, least, end });
                        }
                        buffers.steps += count;
                        Some((*next, end))
                    } else {
                        least.inspect(|least| buffers.left.push(Way::Longer { run: at, end: *least, count: *min })).map(|least| (*next, least))
                    }
                }
                Inst::Choice { first, second } => {
                    buffers.left.push(Way::From { at: *second, pos });
                    Some((*first, pos))
                }
                Inst::Slot { slot, next } => {
                    buffers.left.push(Way::Undo { slot: *slot, before: buffers.slots[*slot] });
                    buffers.slots[*slot] = Some(pos);
                    Some((*next, pos))
                }
                Inst::At { place, next } => is_at(text, pos, *place).then_some((*next, pos)),
            };
        }
    }
}

/// Whether something that isn't a character is at a place in a string.
pub(super) fn is_at(text: &[u8], pos: usize, place: Place) -> bool {
    let is_word = |at: usize| at < text.len() && WORD.contains(char_at(text, at).0);
    // Where the character before it starts.
    let is_after_word = || (0..pos).rev().find(|at| text[*at] & 0xc0 != 0x80).is_some_and(is_word);
    match place {
        Place::Start => pos == 0,
        Place::End => pos == text.len(),
        Place::LineStart => pos == 0 || text[pos - 1] == b'\n',
        Place::LineEnd => pos == text.len() || text[pos] == b'\n',
        Place::WordEnd => is_after_word() != is_word(pos),
        Place::NotWordEnd => is_after_word() == is_word(pos),
        Place::BeforeWord => !is_after_word() && is_word(pos),
        Place::AfterWord => is_after_word() && !is_word(pos),
    }
}

/// How many of these matches there are, and where the last one ends. `add` gets the string from the end of the last one to each match, and the slots of that.
pub(super) fn all_matches(text: &[u8], which: Which, find: &mut dyn FnMut(usize) -> Option<Slots>, add: &mut dyn FnMut(&[u8], &Slots)) -> (usize, usize) {
    let (mut count, mut from, mut done, mut last_end) = (0, 0, 0, None);
    while let Some(slots) = (which != Which::First || count == 0).then(|| find(from)).flatten() {
        let (start, end) = (slots[0].expect("it has a start"), slots[1].expect("it has an end"));
        // An empty match right after another one doesn't count.
        let is_outside = which == Which::Separators && (end == 0 || end == text.len());
        if start == end && (last_end == Some(end) || is_outside) {
            if end == text.len() {
                break;
            }
            from = end + char_at(text, end).1;
            continue;
        }
        add(&text[done..start], &slots);
        count += 1;
        (from, done, last_end) = (end, end, Some(end));
    }
    (count, done)
}

impl Goal {
    /// The string that's made from the matches of another one. `find` returns the slots of the first match from a place on.
    pub(super) fn apply(&self, text: &[u8], find: &mut dyn FnMut(usize) -> Option<Slots>, result: &mut Vec<u8>) {
        let of_group = |slots: &Slots, group: usize| slots[2 * group].zip(slots[2 * group + 1]).map_or(&[][..], |(start, end)| &text[start..end]);
        let (with, which) = match self {
            Goal::Matches | Goal::Count => unreachable!("the result is a number"),
            Goal::Extract { group, is_marked } => {
                let nothing: &[u8] = if *is_marked { &[MISSING] } else { &[] };
                let is_there = |slots: &Slots| slots[2 * group].is_some();
                return result.extend(find(0).filter(|slots| is_there(slots)).as_ref().map_or(nothing, |slots| of_group(slots, *group)));
            }
            Goal::Captures { groups, all } => {
                let mut is_first = true;
                all_matches(text, if *all { Which::All } else { Which::First }, find, &mut |_, slots| {
                    for group in groups {
                        result.extend((!is_first).then_some(SEPARATOR));
                        is_first = false;
                        result.extend(if slots[2 * group].is_some() { of_group(slots, *group) } else { &[MISSING] });
                    }
                });
                return result.extend(is_first.then_some(NO_MATCH));
            }
            Goal::Replace { with, which } => (with, *which),
        };
        let (_, end) = all_matches(text, which, find, &mut |before, slots| {
            result.extend(before);
            for part in with {
                result.extend(match part {
                    Part::Text(text) => text.bytes(),
                    Part::Group(group) => of_group(slots, *group),
                });
            }
        });
        result.extend(&text[end..]);
    }
}
