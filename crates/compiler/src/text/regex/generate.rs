//! Generates the kernels for regular expressions.
//!
//! Each instruction of the program becomes a block that goes on with the next one, or fails. Before the code takes one of
//! several options, it puts the other one on a stack, and that's where it goes on after failing:
//!
//! ```text
//! next string → next place where a match could start → instructions of the program → found
//!                             ↑                          fail ↓    ↑ another option
//!                             └── the stack is empty ←── take from the stack
//! ```
//!
//! Many choices don't need that, because the next byte already tells which option is right. For example, no `/` can be
//! part of `[^/]+`, so if that's what comes next, the run has to end there.
//!
//! The version for ASCII stops when it has to decide something by another byte, and the other version could decide it in another
//! way. As long as that doesn't happen, both do the same. If a byte isn't in `[a-z]`, for example, that's right in both.
//!
//! If the pattern has a bitmap, choices and runs first check whether they were in the same place before. That also helps later
//! searches in the same string, see [`Matcher::forget_start`].

use super::{
    Goal, MISSING, NO_MATCH, Part, Regex, SEPARATOR, Version, Which,
    check::{in_loops, is_open},
    parse::{Place, Set, WORD},
    program::{At, ByteRange, Inst, Program, bytes_of, chars_of, last_bytes},
    table::Table,
};
use crate::{Bytes, SHORT_TEXT, text::{TextVars, TextWork, length, search::{differs, share_of_byte}, text_at}};
use backend::{B16, BitRange, Builder, Cond, D2, Function, Label, Mask, P, Val, Var, X};
use kernels::generate::copy::copy;
use std::{array::from_fn, collections::HashSet, mem::offset_of};

/// How much can be written after the last new string.
pub const COPY_SLACK: usize = 64;

type ByteSet = [bool; 256];

/// In place of where a match ends.
const NOWHERE: u64 = u64::MAX;

/// An entry of the stack: what it's about together with another number, and a position.
const ENTRY: usize = 16;

/// The bits of the first number that say what it's about.
const KIND_BITS: usize = 16;

/// Whether the first byte of a character tells if it's in the set.
pub fn is_simple(set: &Set) -> bool {
    set.0.last().is_none_or(|(from, to)| *to < 0x80 || *from <= 0x80 && *to == char::MAX as u32)
}

/// What the code needs to know about each instruction.
struct Shape {
    is_open: Vec<bool>,
    in_loop: Vec<bool>,
    /// The number of its row in the bitmap.
    rows: Vec<Option<usize>>,
    row_count: usize,
    /// Whether a slot has to get its old value back if what comes after it fails.
    is_unstable: Vec<bool>,
    /// How many instructions put something on the stack.
    pushes: usize,
}

impl Shape {
    fn new(program: &Program, has_bitmap: bool) -> Shape {
        let all = 0..program.insts.len();
        let is_open = |at: At| match program.insts[at] {
            // The code only looks at the next byte, which can be the same for both options, even if the characters aren't.
            Inst::Choice { first, second } if !program.is_certain(first) => {
                let [first, second] = [first, second].map(|at| program.first(at).bytes());
                is_open(program, at) || first.iter().zip(&second).any(|(first, second)| *first && *second)
            }
            _ => is_open(program, at),
        };
        let is_open: Vec<bool> = all.clone().map(is_open).collect();
        let in_loop = in_loops(program);
        let mut row_count = 0;
        let rows = program.insts.iter().map(|inst| {
            (has_bitmap && matches!(inst, Inst::Choice { .. } | Inst::Run { .. })).then(|| {
                row_count += 1;
                row_count - 1
            })
        });
        let rows = rows.collect();
        // The others are set on all ways to a match, so whatever they had before doesn't matter.
        let is_unstable = all.clone().map(|at| matches!(program.insts[at], Inst::Slot { .. }) && (in_loop[at] || can_avoid(program, at))).collect::<Vec<_>>();
        let open = is_open.iter().filter(|is_open| **is_open).count();
        let pushes = if open == 0 { 0 } else { open + is_unstable.iter().filter(|is_unstable| **is_unstable).count() };
        Shape { is_open, in_loop, rows, row_count, is_unstable, pushes }
    }
}

/// Whether there's a match that doesn't go through this instruction.
fn can_avoid(program: &Program, avoided: At) -> bool {
    let (mut seen, mut left) = (vec![false; program.insts.len()], vec![program.start]);
    while let Some(at) = left.pop() {
        if at == avoided || std::mem::replace(&mut seen[at], true) {
            continue;
        }
        if program.insts[at] == Inst::End {
            return true;
        }
        left.extend(program.insts[at].next());
    }
    false
}

/// What decides how much memory a kernel needs.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Needs {
    pushes: usize,
    /// How often each of them can come in the same place, or 0 if there are no loops.
    rounds: usize,
    rows: usize,
}

impl Needs {
    pub fn new(program: &Program, has_bitmap: bool) -> Needs {
        let shape = Shape::new(program, has_bitmap);
        // In a loop, every round looks at another character, or at another choice in the same place, which needs a bitmap.
        let loops = shape.in_loop.iter().zip(&program.insts).filter(|(in_loop, inst)| **in_loop && matches!(inst, Inst::Choice { .. })).count();
        let rounds = if has_bitmap && loops > 0 { loops + 1 } else { loops.min(1) };
        Needs { pushes: shape.pushes, rounds, rows: shape.row_count }
    }

    /// The bytes that the stack and the bitmap need for strings of this length.
    pub fn memory(self, len: usize) -> (usize, usize) {
        let rounds = (self.rounds * (len + 2)).max(1);
        (((self.pushes * rounds) + 2) * ENTRY, self.rows * (len / 8 + 16) + 64)
    }
}

/// The code for one of the versions. If it's the one for ASCII, it returns how many strings are left when it stops.
pub fn kernel(regex: &Regex, version: &Version, is_ascii: bool) -> Function {
    let mut f = Builder::new();
    let (input, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let [strings, stack, bitmap] = [offset_of!(TextWork, strings), offset_of!(TextWork, stack), offset_of!(TextWork, bitmap)].map(|field| {
        let pointer = f.ldr_p(work, field);
        f.variable(pointer)
    });
    if version.needs.pushes > 0 {
        // This is where an attempt fails.
        let nothing = f.constant::<X>(0);
        f.stp_x(nothing, nothing, stack, 0);
    }
    let done = f.label();
    f.branch_zero(left, done);

    let next = f.place_here();
    let (first, rest) = f.ldp_x(input, 0);
    let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: input };
    let (start, len) = (text.start(&mut f), length(&mut f, text.first));
    let (start, len) = (f.variable(start), f.variable(len));
    let stop = is_ascii.then(|| f.label());
    one_string(&mut f, regex, version, stop, text, [start, stack, bitmap, strings, out], len);
    let width = match regex.goal {
        Goal::Matches => size_of::<i32>(),
        Goal::Count => size_of::<i64>(),
        Goal::Extract { .. } | Goal::Captures { .. } | Goal::Replace { .. } => size_of::<Bytes>(),
    };
    for (pointer, by) in [(input, size_of::<Bytes>()), (out, width)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(done);
    if let Some(stop) = stop {
        f.place(stop);
    }
    if let Goal::Replace { .. } | Goal::Captures { .. } = regex.goal {
        f.str_p(strings, work, offset_of!(TextWork, strings));
    }
    f.ret(left);
    f.finish()
}

/// Finds what the goal needs in a string, and writes the result. The pointers are the string's start, the stack, the bitmap, where
/// the next new string goes, and where the result does.
#[allow(clippy::too_many_arguments)]
fn one_string(f: &mut Builder, regex: &Regex, version: &Version, stop: Option<Label>, text: TextVars, [start, stack, bitmap, strings, out]: [Var<P>; 5], len: Var<X>) {
    let zero = f.constant::<X>(0);
    let from = f.variable(zero);
    let mut matcher = Matcher::new(f, regex, version, stop, [start, stack, bitmap], len, from);
    match &regex.goal {
        Goal::Matches => {
            let result = matcher.f.variable(zero);
            let [found, end] = matcher.labels();
            matcher.search(found, end);
            let f = &mut *matcher.f;
            f.place(found);
            let one = f.mov_x_imm(1);
            f.set(result, one);
            f.place(end);
            f.str_w(result, out, 0);
        }
        Goal::Extract { group, is_marked } => {
            // An empty string if there's none.
            let nothing = matcher.f.constant::<X>(if *is_marked { short_text(MISSING) } else { 0 });
            let result = [nothing, zero].map(|number| matcher.f.variable(number));
            let [found, end] = matcher.labels();
            matcher.search(found, end);
            matcher.f.place(found);
            if *is_marked {
                matcher.branch_if_missing(*group, end);
            }
            matcher.take_group(*group, result);
            let f = &mut *matcher.f;
            f.place(end);
            f.stp_x(result[0], result[1], out, 0);
        }
        Goal::Captures { groups, all } => {
            let nothing = matcher.f.constant::<X>(short_text(NO_MATCH));
            let result = [nothing, zero].map(|number| matcher.f.variable(number));
            matcher.take_groups(groups, *all, strings, result);
            matcher.f.stp_x(result[0], result[1], out, 0);
        }
        Goal::Count => {
            let count = matcher.f.variable(zero);
            matcher.all_matches(Which::All, &mut |_, _| {}, &mut |matcher| {
                let more = matcher.f.add_x_imm(count, 1);
                matcher.f.set(count, more);
            });
            matcher.f.str_x(count, out, 0);
        }
        Goal::Replace { with, which } => {
            let result = [text.first, text.rest].map(|number| {
                let number = matcher.f.get(number);
                matcher.f.variable(number)
            });
            if *which == Which::First { matcher.replace_first(with, strings, result) } else { matcher.replace_all(with, *which, strings, result) }
            matcher.f.stp_x(result[0], result[1], out, 0);
        }
    }
}

/// The first number of a text with only this byte. The second one is 0.
fn short_text(byte: u8) -> u64 {
    1 | (byte as u64) << 32
}

/// How to find the places where a match could start.
enum Finder {
    /// Only at the start of the string.
    Anchored,
    /// Any character.
    Everywhere,
    /// Where there's one of these bytes at each of these distances. For patterns that start with a run, only where the run does.
    /// If a match can start with something else than ASCII, only where a character does.
    Probes { probes: Vec<(usize, ByteSet)>, is_run: bool, has_others: bool },
}

/// With more probes, it takes longer to look at all bytes than what's gained by finding fewer wrong ones.
const RARE: f64 = 0.01;
/// How many bytes at the start of a match can be probed.
const PROBED: usize = 8;
/// If it's more likely than this to be the right byte, looking for it doesn't gain anything.
const COMMON: f64 = 0.5;

impl Finder {
    fn new(version: &Version) -> Finder {
        let program = &version.program;
        if version.is_anchored {
            return Finder::Anchored;
        }
        if let Some(set) = version.starts_with_run.as_ref().filter(|set| is_simple(set)) {
            return Finder::Probes { probes: vec![(0, bytes_of(set))], is_run: true, has_others: false };
        }
        let mut probes: Vec<(usize, ByteSet)> = first_bytes(program, shortest(program).min(PROBED)).into_iter().enumerate().collect();
        let has_others = probes.first().is_some_and(|(_, bytes)| has_others(bytes));
        probes.sort_by(|a, b| share(&a.1).total_cmp(&share(&b.1)));
        match probes.first().map(|(_, bytes)| share(bytes)) {
            None | Some(COMMON..) => return Finder::Everywhere,
            Some(..RARE) => probes.truncate(1),
            _ => {}
        }
        probes.truncate(2);
        probes.retain(|(_, bytes)| share(bytes) < COMMON);
        Finder::Probes { probes, is_run: false, has_others }
    }
}

/// How many bytes of a text are one of these, roughly. Most texts only have a single script besides ASCII, so only the most common
/// one of the other bytes counts.
fn share(bytes: &ByteSet) -> f64 {
    let shares = |range: std::ops::Range<usize>| range.filter(|byte| bytes[*byte]).map(|byte| share_of_byte(byte as u8));
    (shares(0..0x80).sum::<u32>() + shares(0x80..0x100).max().unwrap_or(0)) as f64 / 1000.0
}

/// How many bytes a match has at least.
fn shortest(program: &Program) -> usize {
    const UNKNOWN: usize = usize::MAX / 2;
    let mut least = vec![UNKNOWN; program.insts.len()];
    loop {
        let mut has_changed = false;
        for (at, inst) in program.insts.iter().enumerate() {
            let own = match inst {
                Inst::End => 0,
                Inst::Bytes { bytes, .. } => bytes.len(),
                Inst::Set { .. } => 1,
                Inst::Run { min, .. } => *min,
                _ => 0,
            };
            let after = inst.next().into_iter().map(|next| least[next]).min().unwrap_or(0);
            let new = own + after;
            has_changed |= new < least[at];
            least[at] = least[at].min(new);
        }
        if !has_changed {
            return least[program.start];
        }
    }
}

/// Which bytes a match can have at each of its first positions.
fn first_bytes(program: &Program, count: usize) -> Vec<ByteSet> {
    let mut all = vec![[false; 256]; count];
    let (mut seen, mut left) = (HashSet::new(), vec![(program.start, 0)]);
    while let Some((at, offset)) = left.pop() {
        if offset >= count || !seen.insert((at, offset)) {
            continue;
        }
        // If the number of bytes isn't clear, anything can come after the first one.
        let mut add = |bytes: &ByteSet, is_single: bool| {
            all[offset].iter_mut().zip(bytes).for_each(|(all, byte)| *all |= byte);
            if !is_single {
                all[offset + 1..].iter_mut().for_each(|all| *all = [true; 256]);
            }
        };
        match &program.insts[at] {
            Inst::Bytes { bytes, next } => {
                for (range, all) in bytes.iter().zip(&mut all[offset..]) {
                    (0..=255).for_each(|byte| all[byte as usize] |= range.contains(byte));
                }
                left.push((*next, offset + bytes.len()));
            }
            Inst::Set { set, next } => {
                let bytes = bytes_of(set);
                let is_single = !has_others(&bytes);
                add(&bytes, is_single);
                left.extend(is_single.then_some((*next, offset + 1)));
            }
            Inst::Run { set, min, next, .. } => {
                add(&bytes_of(set), false);
                left.extend((*min == 0).then_some((*next, offset)));
            }
            Inst::End => all[offset..].iter_mut().for_each(|all| *all = [true; 256]),
            inst => left.extend(inst.next().into_iter().map(|next| (next, offset))),
        }
    }
    all
}

/// Whether there are any bytes that aren't ASCII.
fn has_others(bytes: &ByteSet) -> bool {
    bytes[0x80..].contains(&true)
}

struct Matcher<'a> {
    f: &'a mut Builder,
    version: &'a Version,
    /// Where to go from a byte that isn't ASCII, if this version is only for that.
    stop: Option<Label>,
    shape: Shape,
    /// Where the string is, and its length. All positions are a number of bytes after the start.
    start: Var<P>,
    len: Var<X>,
    /// Where to search from.
    from: Var<X>,
    at: Var<X>,
    slots: Vec<Var<X>>,
    /// The stack, and where its next entry goes.
    stack: Var<P>,
    top: Var<P>,
    bitmap: Var<P>,
    /// How many bytes a row of the bitmap has.
    row_size: Var<X>,
    /// Of the instructions that something jumps to, and whether they are there already.
    targets: Vec<Option<Label>>,
    is_placed: Vec<bool>,
    left: Vec<At>,
    /// What to do with each kind of entry on the stack. They are numbered from 1 on.
    retries: Vec<Retry>,
    fail: Label,
    /// Where a match goes, once it's clear what happens there.
    found: Option<Label>,
    /// Whether it has to be clear which groups aren't a part of the match.
    marks_missing: bool,
}

#[derive(Clone, Copy)]
struct Retry {
    at: At,
    label: Label,
    /// For a run, where it gives back the next character, given the first position that it needs and the current one.
    step: Option<(Label, Var<X>, Var<X>)>,
}

/// The number of an entry's kind, and its other number.
const KIND: Mask = Mask(BitRange { start: 0, len: KIND_BITS as u32 });

impl<'a> Matcher<'a> {
    fn new(f: &'a mut Builder, regex: &'a Regex, version: &'a Version, stop: Option<Label>, [start, stack, bitmap]: [Var<P>; 3], len: Var<X>, from: Var<X>) -> Self {
        let shape = Shape::new(&version.program, version.has_bitmap);
        let slots = (0..regex.goal.slot_count()).map(|_| f.uninitialized()).collect();
        let (at, top, row_size, fail) = (f.uninitialized(), f.uninitialized(), f.uninitialized(), f.label());
        let count = version.program.insts.len();
        let (targets, is_placed) = (vec![None; count], vec![false; count]);
        let marks_missing = matches!(regex.goal, Goal::Extract { is_marked: true, .. } | Goal::Captures { .. });
        Matcher { marks_missing, f, version, stop, shape, start, len, from, at, slots, stack, top, bitmap, row_size, targets, is_placed, left: vec![], retries: vec![], fail, found: None }
    }

    fn labels<const N: usize>(&mut self) -> [Label; N] {
        from_fn(|_| self.f.label())
    }

    /// If the version for all characters has more of them in this set.
    fn is_reduced(&self, set: &Set) -> bool {
        self.stop.is_some() && self.version.reduced.contains(set)
    }

    /// How many of these bytes there are up to the last one that's from such a set.
    fn count_reduced(&self, bytes: &[ByteRange]) -> usize {
        if self.stop.is_none() {
            return 0;
        }
        // There are no other characters in this version, so each byte is one.
        bytes.iter().rposition(|byte| self.is_reduced(&chars_of(std::slice::from_ref(byte))[0])).map_or(0, |last| last + 1)
    }

    /// Whether everything that's possible from an instruction on stops if the next byte isn't ASCII. Only looks at this many
    /// instructions.
    fn stops_at_next(&self, at: At, most: usize) -> bool {
        let program = &self.version.program;
        most > 0 && match &program.insts[at] {
            Inst::Bytes { bytes, .. } => self.count_reduced(bytes) > 0,
            Inst::Set { set, .. } => self.is_reduced(set),
            // If it takes as few as possible, what comes next is first.
            Inst::Run { set, min: 1.., .. } | Inst::Run { set, greedy: true, .. } if self.is_reduced(set) => true,
            Inst::Run { min: 1.., .. } => false,
            Inst::Run { next, .. } => self.stops_at_next(*next, most - 1),
            Inst::At { place, .. } if place.is_about_words() => true,
            Inst::Slot { next, .. } => self.stops_at_next(*next, most - 1),
            Inst::Choice { first, second } => self.stops_at_next(*first, most - 1) && self.stops_at_next(*second, most - 1),
            Inst::At { .. } | Inst::End => false,
        }
    }

    /// Stops if it's not ASCII.
    fn check_ascii(&mut self, byte: Var<X>) {
        if let Some(stop) = self.stop {
            self.f.branch_x_imm(byte, Cond::AboveEq, 0x80, stop);
        }
    }

    /// Loads a byte and checks it.
    fn byte_at(&mut self, position: Var<X>) -> Var<X> {
        let byte = self.f.ldrb_at(self.start, position);
        let byte = self.f.variable(byte);
        self.check_ascii(byte);
        byte
    }

    fn add(&mut self, position: Var<X>, by: usize) {
        let next = self.f.add_x_imm(position, by);
        self.f.set(position, next);
    }

    /// Emits the search for the first match. This is only possible once.
    fn search(&mut self, found: Label, none: Label) {
        let last = self.start_string(none);
        self.search_from(found, none, last);
    }

    /// Emits what comes before all searches in the same string. Returns the last place where a match could start.
    fn start_string(&mut self, none: Label) -> Var<X> {
        let least = shortest(&self.version.program);
        let least = self.f.constant::<X>(least as u64);
        self.f.branch_x(self.len, Cond::Below, least, none);
        // If the string ends with something else than all matches, there's no need to look at the rest. There's at least one byte,
        // because a match can't be empty then.
        if let Some(bytes) = last_bytes(&self.version.program).filter(|bytes| share(bytes) < COMMON) {
            let last = self.f.sub_x_imm(self.len, 1);
            let last = self.f.variable(last);
            let byte = self.byte_at(last);
            self.test(byte.fixed(), &bytes, none);
        }
        if self.version.has_bitmap {
            self.clear_bitmap();
        }
        let last = self.f.sub_x(self.len, least);
        self.f.variable(last)
    }

    /// Emits the search for the first match that starts at `from` or later, but not after `last`.
    fn search_from(&mut self, found: Label, none: Label, last: Var<X>) {
        let finder = Finder::new(self.version);
        let candidate = self.f.get(self.from);
        let candidate = self.f.variable(candidate);
        let [another, attempt] = self.labels();
        // After failing, the next place that's worth trying is after the run. For runs of ASCII, the finder does that by itself.
        let run = self.version.starts_with_run.as_ref().and_then(|set| Some((set, self.version.table(set)?, self.f.label())));
        // For going on at a later candidate.
        let mut restart = None;
        match &finder {
            Finder::Anchored => self.f.branch_not_zero(self.from, none),
            Finder::Everywhere => {
                self.f.place(attempt);
                self.f.branch_x(candidate, Cond::Above, last, none);
            }
            Finder::Probes { probes, is_run, has_others } => {
                let mut wanted = probes.clone();
                // Everything but bytes in the middle of a character.
                let is_exact = wanted.iter().any(|(offset, bytes)| *offset == 0 && rows(bytes).is_some());
                wanted.extend((*has_others && !is_exact).then_some((0, from_fn(|byte| !(0x80..0xc0).contains(&byte)))));
                restart = Some(self.find(&wanted, *is_run, candidate, last, [another, none]));
            }
        }

        for number in [self.at, self.slots[0]] {
            let candidate = self.f.get(candidate);
            self.f.set(number, candidate);
        }
        // Only some goals make a difference between an empty group and none.
        let nowhere = self.f.constant::<X>(if self.marks_missing { NOWHERE } else { 0 });
        let insts = || self.version.program.insts.iter().zip(&self.shape.is_unstable);
        let is_certain = |slot: usize| insts().any(|(inst, is_unstable)| matches!(inst, Inst::Slot { slot: other, .. } if *other == slot) && !is_unstable);
        for slot in (2..self.slots.len()).filter(|slot| !is_certain(*slot)) {
            self.f.set(self.slots[slot], nowhere);
        }
        if self.shape.pushes > 0 {
            let top = self.f.add_p_imm(self.stack, ENTRY);
            self.f.set(self.top, top);
        }
        self.found = Some(found);
        self.go_to(self.version.program.start);
        while let Some(at) = self.left.pop() {
            self.emit_from(at);
        }

        self.f.place(self.fail);
        if !self.retries.is_empty() {
            self.take_back(run.map_or(another, |(_, _, skip)| skip));
        }
        if let Some((set, table, skip)) = run {
            self.f.place(skip);
            let position = self.f.get(candidate);
            self.f.set(self.at, position);
            self.scan_looking_up(None, set, table, another);
            let (before, after) = (self.f.get(candidate), self.f.get(self.at));
            let before = self.f.variable(before);
            self.f.set(candidate, after);
            // If it wasn't a run at all, this goes on after that character.
            if let Some(restart) = restart {
                self.f.branch_x(self.at, Cond::Above, before, restart);
            }
        }
        match finder {
            Finder::Anchored => {
                self.f.place(another);
                self.f.jump(none);
                self.f.place(attempt);
                self.f.jump(none);
            }
            Finder::Everywhere => {
                self.f.place(another);
                self.f.branch_x(candidate, Cond::AboveEq, last, none);
                let next = self.f.place_here();
                self.add(candidate, 1);
                // The end isn't in the middle of a character, whatever comes after it.
                self.f.branch_x(candidate, Cond::AboveEq, self.len, attempt);
                let byte = self.byte_at(candidate);
                let kind = self.f.and_x_imm(byte, Mask(BitRange { start: 6, len: 2 }));
                self.f.branch_x_imm(kind, Cond::Ne, 0x80, attempt);
                self.f.branch_x(candidate, Cond::Below, last, next);
                self.f.jump(none);
            }
            Finder::Probes { .. } => {
                self.f.jump(another);
                self.f.place(attempt);
                self.f.jump(none);
            }
        }
    }

    /// Emits the search for places with the right bytes, 16 at a time. Sets `candidate` to the next one, and places `another` for
    /// going on after that. Returns where to start again from a later candidate.
    fn find(&mut self, probes: &[(usize, ByteSet)], is_run: bool, candidate: Var<X>, last: Var<X>, [another, none]: [Label; 2]) -> Label {
        let restart = self.f.place_here();
        let block = self.f.get(candidate);
        let block = self.f.variable(block);
        let zero = self.f.constant::<X>(0);
        // Four bits for each byte, of which only the last one can be set.
        let hits = self.f.variable(zero);
        // Whether the byte before the block belongs to a run, also with four bits.
        let before = self.f.variable(zero);
        // In the version for ASCII, another byte can be the reason why the search misses a place from which the last probe is at this
        // byte or after it. So that's a hit for the first one of them. If there's only the first byte to look at, it's enough
        // to know whether a match can start with another one.
        let farthest = probes.iter().map(|(offset, _)| *offset).max().expect("there's at least one probe");
        let stop = self.stop.filter(|_| farthest > 0 || self.version.starts_with_others);
        if let Some(stop) = stop && farthest > 0 {
            // For these bytes, the first such place would be before the start.
            self.f.branch_x(block, Cond::Above, last, none);
            let bytes = self.f.ldr_x_byte(self.start, block);
            let others = self.f.constant::<X>(0x8080_8080_8080_8080 >> (64 - 8 * farthest));
            let others = self.f.and_x(bytes, others);
            self.f.branch_not_zero(others, stop);
        }
        let scan = self.f.place_here();
        self.f.branch_x(block, Cond::Above, last, none);
        let from = self.f.add_p(self.start, block);
        let (mut all, mut others): (Option<Val<B16>>, _) = (None, None);
        for (offset, wanted) in probes {
            let bytes = self.f.ldur_q(from, *offset).cast();
            let is_wanted = match stop {
                Some(_) if probes.len() == 1 => members(self.f, bytes, &from_fn(|byte| wanted[byte] || byte >= 0x80)),
                _ => members(self.f, bytes, wanted),
            };
            if stop.is_some() && probes.len() > 1 && *offset == farthest {
                others = Some(negative(self.f, bytes));
            }
            all = Some(all.map_or(is_wanted, |all| self.f.and(all, is_wanted)));
        }
        let mut all = all.expect("there's at least one probe");
        if let Some(others) = others {
            all = self.f.orr(all, others);
        }
        let mut places = nibbles(self.f, all);
        if is_run {
            let moved = self.f.lsl_x(places, 4);
            let is_inside = self.f.orr_x(moved, before);
            let after = self.f.lsr_x(places, 60);
            self.f.set(before, after);
            let inside = self.f.and_x(places, is_inside);
            places = self.f.eor_x(places, inside);
        }
        let single = self.f.constant::<X>(0x8888_8888_8888_8888);
        let places = self.f.and_x(places, single);
        self.f.set(hits, places);
        self.add(block, 16);

        self.f.place(another);
        self.f.branch_zero(hits, scan);
        let first = self.f.trailing_zeros_x(hits);
        let first = self.f.lsr_x(first, 2);
        let place = self.f.add_x(block, first);
        let place = self.f.sub_x_imm(place, 16);
        self.f.set(candidate, place);
        let fewer = self.f.sub_x_imm(hits, 1);
        let fewer = self.f.and_x(hits, fewer);
        self.f.set(hits, fewer);
        self.f.branch_x(candidate, Cond::Above, last, none);
        // An attempt looks at the first byte anyway.
        if stop.is_some() && farthest > 0 {
            let probed = self.f.add_x_imm(candidate, farthest);
            let probed = self.f.variable(probed);
            self.byte_at(probed);
        }
        restart
    }

    /// Each row has a bit for all positions, including the end, and some more that are written along with them.
    fn clear_bitmap(&mut self) {
        let f = &mut *self.f;
        let size = f.lsr_x(self.len, 3);
        let size = f.add_x_imm(size, 16);
        let size = f.and_x_imm(size, Mask(BitRange { start: 3, len: 61 }));
        f.set(self.row_size, size);
        let rows = f.constant::<X>(self.shape.row_count as u64);
        let left = f.mul_x(size, rows);
        let (left, to) = (f.variable(left), f.get(self.bitmap));
        let to = f.variable(to);
        let none = f.constant::<D2>([0; 2]);
        let next = f.place_here();
        f.stp_q(none, none, to, 0);
        let after = f.add_p_imm(to, 32);
        f.set(to, after);
        let fewer = f.sub_x_imm(left, 32);
        f.set(left, fewer);
        f.branch_x_imm(left, Cond::Gt, 0, next);
    }

    /// Clears what the bitmap says about `from`, before another search starts there.
    ///
    /// The rest can stay, so all searches in a string together take linear time. Whatever was tried after the end of the last
    /// match has failed, together with everything that can follow from it, or the match would have ended there. So it would only
    /// fail again. But right at the end, there's also what led to the match.
    fn forget_start(&mut self) {
        let f = &mut *self.f;
        let place = f.lsr_x(self.from, 3);
        let place = f.add_p(self.bitmap, place);
        let place = f.variable(place);
        let shift = f.and_x_imm(self.from, Mask(BitRange { start: 0, len: 3 }));
        let (one, all) = (f.constant::<X>(1), f.constant::<X>(u64::MAX));
        let bit = f.lsl_x_by(one, shift);
        let others = f.eor_x(bit, all);
        let others = f.variable(others);
        let rows = f.constant::<X>(self.shape.row_count as u64);
        let rows = f.variable(rows);
        let next = f.place_here();
        let known = f.ldr_x(place, 0);
        let known = f.and_x(known, others);
        f.str_x(known, place, 0);
        let after = f.add_p(place, self.row_size);
        f.set(place, after);
        let fewer = f.sub_x_imm(rows, 1);
        f.set(rows, fewer);
        f.branch_not_zero(rows, next);
    }

    // ---- Going from one instruction to the next ----

    /// The label of an instruction, which is emitted later if it isn't there yet.
    fn target(&mut self, at: At) -> Label {
        if let Some(label) = self.targets[at] {
            return label;
        }
        let label = self.f.label();
        self.targets[at] = Some(label);
        self.left.push(at);
        label
    }

    fn go_to(&mut self, at: At) {
        let label = self.target(at);
        self.f.jump(label);
    }

    /// Emits an instruction and what comes after it, as far as it isn't there.
    fn emit_from(&mut self, mut at: At) {
        while !std::mem::replace(&mut self.is_placed[at], true) {
            let label = self.targets[at].expect("something jumps there");
            self.f.place(label);
            let Some(next) = self.emit(at) else { return };
            if self.is_placed[next] {
                return self.go_to(next);
            }
            // No need to jump.
            if self.targets[next].is_none() {
                self.targets[next] = Some(self.f.label());
            }
            at = next;
        }
    }

    /// Emits a single instruction. Returns the one that has to come right after it.
    fn emit(&mut self, at: At) -> Option<At> {
        let program = &self.version.program;
        match &program.insts[at] {
            Inst::End => {
                let end = self.f.get(self.at);
                self.f.set(self.slots[1], end);
                self.f.jump(self.found.expect("there's a search"));
                None
            }
            Inst::Bytes { bytes, next } => {
                self.compare(bytes);
                Some(*next)
            }
            Inst::Set { set, next } => {
                self.take_one(set, self.fail);
                Some(*next)
            }
            Inst::Slot { slot, next } => {
                let slot = self.slots[*slot];
                if self.shape.is_unstable[at] && self.shape.pushes > 0 {
                    let (kind, before) = (self.retry(at, None), self.f.get(slot));
                    self.push(kind, before);
                }
                let position = self.f.get(self.at);
                self.f.set(slot, position);
                Some(*next)
            }
            Inst::At { place, next } => {
                self.check_place(*place);
                Some(*next)
            }
            Inst::Choice { first, second } => {
                self.visit(at, self.fail);
                if program.is_certain(*first) {
                    return Some(*first);
                }
                // If the next byte is wrong for the first option, it's not worth trying.
                let wanted = program.first(*first);
                let bytes = wanted.bytes();
                if bytes != [true; 256] || !wanted.end {
                    let other = self.target(*second);
                    if self.shape.is_open[at] || !wanted.end || bytes != [false; 256] {
                        let (ends, goes_on) = (self.f.label(), self.f.label());
                        self.f.branch_x(self.at, Cond::AboveEq, self.len, ends);
                        let byte = self.byte_at(self.at);
                        self.test(byte.fixed(), &bytes, other);
                        self.f.jump(goes_on);
                        self.f.place(ends);
                        if !wanted.end {
                            self.f.jump(other);
                        }
                        self.f.place(goes_on);
                    } else {
                        self.f.branch_x(self.at, Cond::Below, self.len, other);
                    }
                }
                if self.shape.is_open[at] {
                    self.target(*second);
                    let (kind, position) = (self.retry(at, None), self.f.get(self.at));
                    self.push(kind, position);
                }
                Some(*first)
            }
            Inst::Run { set, min, max, greedy, next } => {
                match (self.shape.is_open[at], greedy) {
                    (true, false) => self.run_lazily(at, set, *min, *max),
                    // It takes no more than it needs.
                    (false, false) if program.is_certain(*next) => self.run(at, set, *min, Some(*min)),
                    _ => self.run(at, set, *min, *max),
                }
                Some(*next)
            }
        }
    }

    // ---- The stack ----

    /// The kind of an entry for this instruction.
    fn retry(&mut self, at: At, step: Option<(Label, Var<X>, Var<X>)>) -> Val<X> {
        let label = self.f.label();
        self.retries.push(Retry { at, label, step });
        self.f.constant::<X>(self.retries.len() as u64)
    }

    fn push(&mut self, kind: Val<X>, position: Val<X>) {
        self.f.stp_x(kind, position, self.top, 0);
        let after = self.f.add_p_imm(self.top, ENTRY);
        self.f.set(self.top, after);
    }

    /// Emits what happens after failing. If nothing is left on the stack, the attempt is over.
    fn take_back(&mut self, over: Label) {
        let before = self.f.sub_p_imm(self.top, ENTRY);
        self.f.set(self.top, before);
        let (first, position) = self.f.ldp_x(before, 0);
        let (first, position) = (self.f.variable(first), self.f.variable(position));
        let kind = self.f.and_x_imm(first, KIND);
        let retries = std::mem::take(&mut self.retries);
        for (i, retry) in retries.iter().enumerate() {
            self.f.branch_x_imm(kind, Cond::Eq, i + 1, retry.label);
        }
        self.f.jump(over);
        for (i, Retry { at, label, step }) in retries.into_iter().enumerate() {
            self.f.place(label);
            match &self.version.program.insts[at] {
                Inst::Slot { slot, .. } => {
                    let before = self.f.get(position);
                    self.f.set(self.slots[*slot], before);
                    self.f.jump(self.fail);
                }
                Inst::Choice { second, .. } => {
                    let position = self.f.get(position);
                    self.f.set(self.at, position);
                    self.go_to(*second);
                }
                Inst::Run { set, greedy: true, next, .. } => {
                    let (step, low, high) = step.expect("it's a run");
                    let least = self.f.lsr_x(first, KIND_BITS);
                    self.f.set(low, least);
                    let position = self.f.get(position);
                    self.f.set(high, position);
                    self.f.place(step);
                    self.give_back(i + 1, set, *next, low, high);
                }
                Inst::Run { set, min, max, next, .. } => {
                    let taken = self.f.lsr_x(first, KIND_BITS);
                    let taken = self.f.variable(taken);
                    let position = self.f.get(position);
                    self.f.set(self.at, position);
                    self.take_more(i + 1, at, set, max.map(|max| max - min), *next, taken);
                }
                _ => unreachable!("the others only have one option"),
            }
        }
    }

    /// Without the last character of a run, and all others where what comes next can't start.
    fn give_back(&mut self, kind: usize, set: &Set, next: At, low: Var<X>, high: Var<X>) {
        let again = self.f.place_here();
        self.f.branch_x(high, Cond::BelowEq, low, self.fail);
        let same = self.f.place_here();
        let before = self.f.sub_x_imm(high, 1);
        self.f.set(high, before);
        let byte = self.f.ldrb_at(self.start, high);
        let byte = self.f.variable(byte);
        if has_others(&bytes_of(set)) {
            let kind = self.f.and_x_imm(byte, Mask(BitRange { start: 6, len: 2 }));
            let is_start = self.f.label();
            self.f.branch_x_imm(kind, Cond::Ne, 0x80, is_start);
            self.f.branch_x(high, Cond::Above, low, same);
            self.f.place(is_start);
        }
        let wanted = self.version.program.first(next).bytes();
        self.test(byte.fixed(), &wanted, again);
        let (kind, moved) = (self.f.constant::<X>(kind as u64), self.f.lsl_x(low, KIND_BITS));
        let first = self.f.orr_x(kind, moved);
        let position = self.f.get(high);
        self.push(first, position);
        let position = self.f.get(high);
        self.f.set(self.at, position);
        self.go_to(next);
    }

    /// One more character for a run that takes as few as possible, and more of them as long as what comes next can't start.
    fn take_more(&mut self, kind: usize, at: At, set: &Set, most: Option<usize>, next: At, taken: Var<X>) {
        let again = self.f.place_here();
        if let Some(most) = most {
            self.f.branch_x_imm(taken, Cond::AboveEq, most, self.fail);
        }
        self.take_one(set, self.fail);
        if most.is_none() {
            self.visit(at, self.fail);
        } else {
            self.add(taken, 1);
        }
        let wanted = self.version.program.first(next).bytes();
        let ends = self.f.label();
        self.f.branch_x(self.at, Cond::AboveEq, self.len, ends);
        let byte = self.byte_at(self.at);
        self.test(byte.fixed(), &wanted, again);
        self.f.place(ends);
        let (kind, moved) = (self.f.constant::<X>(kind as u64), self.f.lsl_x(taken, KIND_BITS));
        let first = self.f.orr_x(kind, moved);
        let position = self.f.get(self.at);
        self.push(first, position);
        self.go_to(next);
    }

    /// Fails at once if this instruction was in the same place before.
    fn visit(&mut self, at: At, seen: Label) {
        let Some(row) = self.shape.rows[at] else { return };
        let f = &mut *self.f;
        let row = f.constant::<X>(row as u64);
        let row = f.madd_p(self.bitmap, row, self.row_size);
        let word = f.lsr_x(self.at, 6);
        let place = f.add_p_scaled(row, word, 3);
        let bits = f.ldr_x(place, 0);
        // Both only look at the last 6 bits of the position.
        let bit = f.lsr_x_by(bits, self.at);
        let bit = f.and_x_imm(bit, Mask(BitRange { start: 0, len: 1 }));
        f.branch_not_zero(bit, seen);
        let one = f.constant::<X>(1);
        let bit = f.lsl_x_by(one, self.at);
        let bits = f.orr_x(bits, bit);
        f.str_x(bits, place, 0);
    }

    // ---- Runs ----

    /// As many characters as possible, or up to a number.
    fn run(&mut self, at: At, set: &Set, mut min: usize, max: Option<usize>) {
        let is_open = self.shape.is_open[at];
        let step = is_open.then(|| (self.f.label(), self.f.uninitialized::<X>(), self.f.uninitialized::<X>()));
        let bytes = bytes_of(set);
        // Positions that something was tried from before. Everything after them has failed as well.
        let seen = self.f.label();
        let has_row = self.shape.rows[at].is_some();
        if has_row && max.is_some() {
            self.visit(at, self.fail);
        }
        // The first character stays in any case, and it can have several bytes.
        if max.is_none() && min == 1 && (has_row || is_open && has_others(&bytes)) {
            self.take_one(set, self.fail);
            min = 0;
        }
        let entry = self.f.get(self.at);
        let entry = self.f.variable(entry);
        let low = self.f.get(entry);
        let low = self.f.variable(low);
        if is_simple(set) && (max.is_none() || !has_others(&bytes)) {
            let mut limit = self.len;
            if let Some(max) = max {
                let end = self.f.add_x_imm(entry, max);
                let end = self.f.select_x(end, Cond::Below, self.len, end, self.len);
                limit = self.f.variable(end);
            }
            if has_row && max.is_none() { self.scan_unseen(at, &bytes, seen) } else { self.scan(&bytes, limit) }
            // What comes next often checks the byte after the run anyway.
            let next = self.version.program.insts[at].next()[0];
            let is_reduced = self.is_reduced(set);
            let is_checked = max.is_none() && self.stops_at_next(next, 10);
            if is_reduced && !is_checked {
                self.check_end(limit);
            }
            if min > 0 {
                let least = self.f.add_x_imm(entry, min);
                self.f.set(low, least);
                if is_reduced && is_checked {
                    let has_enough = self.f.label();
                    self.f.branch_x(self.at, Cond::AboveEq, low, has_enough);
                    self.check_end(limit);
                    self.f.jump(self.fail);
                    self.f.place(has_enough);
                } else {
                    self.f.branch_x(self.at, Cond::Below, low, self.fail);
                }
            }
        } else if let Some(table) = self.version.table(set).filter(|_| max.is_none() && min <= 1) {
            self.scan_looking_up(Some(at), set, table, seen);
            if min > 0 {
                self.f.branch_x(self.at, Cond::BelowEq, entry, self.fail);
            }
        } else {
            let zero = self.f.constant::<X>(0);
            let count = self.f.variable(zero);
            let (next, end) = (self.f.place_here(), self.f.label());
            if let Some(max) = max {
                self.f.branch_x_imm(count, Cond::AboveEq, max, end);
            } else {
                self.visit(at, seen);
            }
            self.take_one(set, end);
            self.add(count, 1);
            if min > 0 {
                let min = self.f.constant::<X>(min as u64);
                let least = self.f.select_x(count, Cond::Eq, min, self.at, low);
                self.f.set(low, least);
            }
            self.f.jump(next);
            self.f.place(end);
            if min > 0 {
                self.f.branch_x_imm(count, Cond::Below, min, self.fail);
            }
        }
        let after = self.f.label();
        if let Some(step) = step {
            let kind = self.retry(at, Some(step));
            let moved = self.f.lsl_x(low, KIND_BITS);
            let (first, position) = (self.f.orr_x(kind, moved), self.f.get(self.at));
            self.push(first, position);
        }
        self.f.jump(after);
        self.f.place(seen);
        match step {
            // What's before that wasn't tried yet.
            Some((step, first, last)) => {
                for (to, from) in [(first, low), (last, self.at)] {
                    let position = self.f.get(from);
                    self.f.set(to, position);
                }
                self.f.jump(step);
            }
            None => self.f.jump(self.fail),
        }
        self.f.place(after);
    }

    /// As few characters as possible.
    fn run_lazily(&mut self, at: At, set: &Set, min: usize, max: Option<usize>) {
        if max.is_some() {
            self.visit(at, self.fail);
        }
        if min > 0 {
            let count = self.f.constant::<X>(min as u64);
            let count = self.f.variable(count);
            let next = self.f.place_here();
            self.take_one(set, self.fail);
            let fewer = self.f.sub_x_imm(count, 1);
            self.f.set(count, fewer);
            self.f.branch_not_zero(count, next);
        }
        if max.is_none() {
            self.visit(at, self.fail);
        }
        let (kind, position) = (self.retry(at, None), self.f.get(self.at));
        self.push(kind, position);
    }

    /// Moves on to the first byte that isn't one of these, or to a limit.
    fn scan(&mut self, bytes: &ByteSet, limit: Var<X>) {
        let [stops, end] = self.labels();
        let next = self.f.place_here();
        let block = self.f.ldr_q_byte(self.start, self.at).cast();
        let outside = members(self.f, block, &bytes.map(|byte| !byte));
        let places = nibbles(self.f, outside);
        let places = self.f.variable(places);
        self.f.branch_not_zero(places, stops);
        self.add(self.at, 16);
        self.f.branch_x(self.at, Cond::Below, limit, next);
        self.f.jump(end);
        self.f.place(stops);
        let count = self.f.trailing_zeros_x(places);
        let count = self.f.lsr_x(count, 2);
        let after = self.f.add_x(self.at, count);
        self.f.set(self.at, after);
        self.f.place(end);
        self.not_beyond(limit);
    }

    /// Checks the byte that ends a run, unless it's at the limit.
    fn check_end(&mut self, limit: Var<X>) {
        let done = self.f.label();
        self.f.branch_x(self.at, Cond::AboveEq, limit, done);
        self.byte_at(self.at);
        self.f.place(done);
    }

    fn not_beyond(&mut self, limit: Var<X>) {
        let position = self.f.select_x(self.at, Cond::Below, limit, self.at, limit);
        self.f.set(self.at, position);
    }

    /// The same, but it writes down all positions on the way, and jumps if it comes to one that it knows.
    fn scan_unseen(&mut self, at: At, bytes: &ByteSet, seen: Label) {
        const STEP: u64 = 16;
        let row = self.shape.rows[at].expect("the pattern has a bitmap");
        let row = self.f.constant::<X>(row as u64);
        let row = self.f.madd_p(self.bitmap, row, self.row_size);
        let row = self.f.variable(row);
        let (next, end) = (self.f.place_here(), self.f.label());
        let f = &mut *self.f;
        let block = f.ldr_q_byte(self.start, self.at).cast();
        let outside = members(f, block, &bytes.map(|byte| !byte));
        let places = nibbles(f, outside);
        let stops = f.trailing_zeros_x(places);
        let stops = f.lsr_x(stops, 2);

        // The bits of the same positions don't have to start at a whole byte.
        let place = f.lsr_x(self.at, 3);
        let place = f.add_p(row, place);
        let shift = f.and_x_imm(self.at, Mask(BitRange { start: 0, len: 3 }));
        let bits = f.ldr_x(place, 0);
        let known = f.lsr_x_by(bits, shift);
        let known = f.and_x_imm(known, Mask(BitRange { start: 0, len: STEP as u32 }));
        // If there are none, it's certainly after where the run stops.
        let none = f.constant::<X>(1 << (STEP + 1));
        let known = f.orr_x(known, none);
        let first_known = f.trailing_zeros_x(known);
        let count = f.select_x(first_known, Cond::Below, stops, first_known, stops);
        // Also the position after the last character, unless it's in the next step.
        let (step, one, two) = (f.constant::<X>(STEP), f.constant::<X>(1), f.constant::<X>(2));
        let marked = f.lsl_x_by(two, count);
        let marked = f.sub_x(marked, one);
        let marked = f.and_x_imm(marked, Mask(BitRange { start: 0, len: STEP as u32 }));
        let marked = f.lsl_x_by(marked, shift);
        let bits = f.orr_x(bits, marked);
        f.str_x(bits, place, 0);
        let after = f.add_x(self.at, count);
        f.set(self.at, after);
        f.branch_x(first_known, Cond::BelowEq, stops, seen);
        f.branch_x(stops, Cond::Below, step, end);
        f.branch_x(self.at, Cond::BelowEq, self.len, next);
        f.place(end);
        self.not_beyond(self.len);
    }

    /// Moves past all characters from the set. Those that aren't ASCII are looked up one by one. If it's about an instruction that
    /// has a row in the bitmap, this also writes down the positions, and jumps if it comes to one that it knows.
    fn scan_looking_up(&mut self, at: Option<At>, set: &Set, table: &Table, seen: Label) {
        let at = at.filter(|at| self.shape.rows[*at].is_some());
        let ascii: ByteSet = from_fn(|byte| byte < 0x80 && set.contains(byte as u32));
        let [others, more, end] = self.labels();
        let next = self.f.place_here();
        match at {
            Some(at) => self.scan_unseen(at, &ascii, seen),
            None => self.scan(&ascii, self.len),
        }
        self.f.branch_x(self.at, Cond::AboveEq, self.len, end);
        let byte = self.f.ldrb_at(self.start, self.at);
        let byte = self.f.variable(byte);
        self.f.branch_x_imm(byte, Cond::Below, 0x80, end);

        self.f.place(others);
        self.look_up(table, byte, end);
        self.f.branch_x(self.at, Cond::AboveEq, self.len, more);
        let following = self.f.ldrb_at(self.start, self.at);
        self.f.set(byte, following);
        self.f.branch_x_imm(byte, Cond::Below, 0x80, next);
        self.f.place(more);
        if let Some(at) = at {
            self.visit(at, seen);
        }
        self.f.branch_x(self.at, Cond::Below, self.len, others);
        self.f.place(end);
    }

    // ---- Single characters and places ----

    /// Moves past a character from this set, or jumps if it isn't one.
    fn take_one(&mut self, set: &Set, no: Label) {
        self.f.branch_x(self.at, Cond::AboveEq, self.len, no);
        let bytes = bytes_of(set);
        if is_simple(set) {
            let byte = self.f.ldrb_at(self.start, self.at);
            let byte = self.f.variable(byte);
            if self.is_reduced(set) {
                self.check_ascii(byte);
            }
            self.test(byte.fixed(), &bytes, no);
            if !has_others(&bytes) {
                return self.add(self.at, 1);
            }
            let size = self.size_of_char(byte.fixed());
            return self.skip(size);
        }
        let table = self.version.table(set).expect("there is one for each of these sets");
        let [other, done] = self.labels();
        let byte = self.f.ldrb_at(self.start, self.at);
        let byte = self.f.variable(byte);
        self.f.branch_x_imm(byte, Cond::AboveEq, 0x80, other);
        self.test(byte.fixed(), &from_fn(|byte| byte < 0x80 && bytes[byte]), no);
        self.add(self.at, 1);
        self.f.jump(done);
        self.f.place(other);
        self.look_up(table, byte, no);
        self.f.place(done);
    }

    /// Moves past a character that isn't ASCII and starts with this byte, or jumps if it's not in the table.
    fn look_up(&mut self, table: &Table, first: Var<X>, no: Label) {
        let [longer, done] = self.labels();
        self.f.branch_x_imm(first, Cond::AboveEq, 0xe0, longer);
        let is_in = self.is_in(table, first, self.at, false);
        self.f.branch_zero(is_in, no);
        let two = self.f.constant::<X>(2);
        self.skip(two);
        self.f.jump(done);
        self.f.place(longer);
        let is_in = self.is_in(table, first, self.at, true);
        self.f.branch_zero(is_in, no);
        let size = self.size_of_char(first.fixed());
        self.skip(size);
        self.f.place(done);
    }

    /// Whether the character at a position is in the table. It starts with this byte, and has two bytes, or more if it's `longer`.
    fn is_in(&mut self, table: &Table, first: Var<X>, at: Var<X>, longer: bool) -> Val<X> {
        let f = &mut *self.f;
        let (place, words) = (f.add_p(self.start, at), f.constant::<P>(table.words()));
        let low = |f: &mut Builder, byte: Val<X>, bits: u32| f.and_x_imm(byte, Mask(BitRange { start: 0, len: bits }));
        let second = f.ldrb(place, 1);
        let (word, last) = if longer {
            let [third, fourth] = [2, 3].map(|i| f.ldrb(place, i));
            let [second, third, fourth] = [second, third, fourth].map(|byte| low(f, byte, 6));
            let mut with = |bits: u32, others: &[Val<X>]| {
                let first = low(f, first.fixed(), bits);
                others.iter().fold(first, |all, other| f.add_x_lsl(*other, all, 6))
            };
            let (three, four) = (with(4, &[second, third]), with(3, &[second, third, fourth]));
            let has_four = f.constant::<X>(0xf0);
            let char = f.select_x(first, Cond::Below, has_four, three, four);
            let (index, block) = (f.constant::<P>(table.index()), f.lsr_x(char, 10));
            let (start, word) = (f.ldrh_at(index, block), f.lsr_x(char, 6));
            let word = low(f, word, 4);
            (f.add_x(start, word), char)
        } else {
            (low(f, first.fixed(), 5), second)
        };
        // Only the last 6 bits of the distance matter.
        let bits = f.ldr_x_at(words, word);
        let bit = f.lsr_x_by(bits, last);
        low(f, bit, 1)
    }

    /// Goes on by this many bytes, but not beyond the end, where text that isn't valid can be cut off.
    fn skip(&mut self, size: Val<X>) {
        let after = self.f.add_x(self.at, size);
        self.f.set(self.at, after);
        self.not_beyond(self.len);
    }

    fn size_of_char(&mut self, first: Val<X>) -> Val<X> {
        let f = &mut *self.f;
        let mut size = f.constant::<X>(1);
        for from in [0xc0, 0xe0, 0xf0] {
            let from = f.constant::<X>(from);
            let has_more = f.compare_x(first, Cond::AboveEq, from);
            size = f.add_x(size, has_more);
        }
        size
    }

    /// Jumps if the byte isn't one of these.
    fn test(&mut self, byte: Val<X>, wanted: &ByteSet, no: Label) {
        let f = &mut *self.f;
        let range = |wanted: bool, bytes: &ByteSet| {
            let first = bytes.iter().position(|byte| *byte == wanted)?;
            let last = bytes.iter().rposition(|byte| *byte == wanted)?;
            bytes[first..=last].iter().all(|byte| *byte == wanted).then_some((first, last))
        };
        if !wanted.contains(&true) {
            return f.jump(no);
        }
        match (range(true, wanted), range(false, wanted)) {
            _ if !wanted.contains(&false) => {}
            (Some((first, last)), _) if first == last => f.branch_x_imm(byte, Cond::Ne, first, no),
            (_, Some((first, last))) if first == last => f.branch_x_imm(byte, Cond::Eq, first, no),
            (Some((first, last)), _) => {
                let distance = f.sub_x_imm(byte, first);
                f.branch_x_imm(distance, Cond::Above, last - first, no);
            }
            (_, Some((first, last))) => {
                let distance = f.sub_x_imm(byte, first);
                f.branch_x_imm(distance, Cond::BelowEq, last - first, no);
            }
            _ => {
                let bit = bit_of(f, byte, wanted);
                f.branch_zero(bit, no);
            }
        }
    }

    /// Moves past these bytes, or fails.
    fn compare(&mut self, bytes: &[ByteRange]) {
        let all = bytes;
        let f = &mut *self.f;
        let end = f.add_x_imm(self.at, bytes.len());
        f.branch_x(end, Cond::Above, self.len, self.fail);
        let place = f.add_p(self.start, self.at);
        if bytes.iter().all(|byte| byte.from == byte.to) {
            let (wanted, fold): (Vec<u8>, Vec<u8>) = bytes.iter().map(|byte| (byte.from, byte.fold)).unzip();
            let different = differs(f, place, &wanted, &fold);
            self.fail_if(different, bytes);
        } else {
            for (i, bytes) in bytes.chunks(16).enumerate() {
                let f = &mut *self.f;
                let place = f.add_p(self.start, self.at);
                let place = f.add_bytes(place, i * 16);
                let mut found: Val<B16> = f.ldr_q(place, 0).cast();
                // ByteSet after the last one can be anything.
                let of = |number: fn(&ByteRange) -> u8, other: u8| from_fn(|i| bytes.get(i).map_or(other, number));
                if bytes.iter().any(|byte| byte.fold != 0) {
                    let fold = f.constant::<B16>(of(|byte| byte.fold, 0));
                    found = f.orr(found, fold);
                }
                let (from, size) = (f.constant::<B16>(of(|byte| byte.from, 0)), f.constant::<B16>(of(|byte| byte.to - byte.from, 0xff)));
                let distance = f.sub_16b(found, from);
                let wrong = f.cmhi_16b(distance, size);
                let any = nibbles(f, wrong);
                self.fail_if(any, &all[..i * 16 + bytes.len()]);
            }
        }
        self.add(self.at, bytes.len());
    }

    /// Fails if some of the next bytes aren't these.
    fn fail_if(&mut self, wrong: Val<X>, bytes: &[ByteRange]) {
        let count = self.count_reduced(bytes);
        let Some(stop) = self.stop.filter(|_| count > 0) else { return self.f.branch_not_zero(wrong, self.fail) };
        let right = self.f.label();
        self.f.branch_zero(wrong, right);
        for start in (0..count).step_by(8) {
            let place = self.f.add_p(self.start, self.at);
            let place = self.f.add_bytes(place, start);
            let bytes = self.f.ldr_x(place, 0);
            let others = self.f.constant::<X>(0x8080_8080_8080_8080 >> (64 - 8 * (count - start).min(8)));
            let others = self.f.and_x(bytes, others);
            self.f.branch_not_zero(others, stop);
        }
        self.f.jump(self.fail);
        self.f.place(right);
    }

    /// Fails if the position isn't such a place.
    fn check_place(&mut self, place: Place) {
        let (f, at, len, fail) = (&mut *self.f, self.at, self.len, self.fail);
        match place {
            Place::Start => f.branch_not_zero(at, fail),
            Place::End => f.branch_x(at, Cond::Ne, len, fail),
            Place::LineStart | Place::LineEnd => {
                let is_there = f.label();
                let byte = if place == Place::LineStart {
                    f.branch_zero(at, is_there);
                    let before = f.sub_x_imm(at, 1);
                    f.ldrb_at(self.start, before)
                } else {
                    f.branch_x(at, Cond::AboveEq, len, is_there);
                    f.ldrb_at(self.start, at)
                };
                f.branch_x_imm(byte, Cond::Ne, b'\n' as usize, fail);
                f.place(is_there);
            }
            Place::WordEnd | Place::NotWordEnd | Place::BeforeWord | Place::AfterWord => {
                let [before, after] = match self.version.table(&WORD) {
                    Some(table) => self.words_around(table),
                    None => self.ascii_words_around(),
                };
                match place {
                    Place::BeforeWord => {
                        let is_start = self.f.bic_x(after, before);
                        self.f.branch_zero(is_start, fail);
                    }
                    Place::AfterWord => {
                        let is_end = self.f.bic_x(before, after);
                        self.f.branch_zero(is_end, fail);
                    }
                    _ => {
                        let is_either = self.f.eor_x(before, after);
                        if place == Place::WordEnd { self.f.branch_zero(is_either, fail) } else { self.f.branch_not_zero(is_either, fail) }
                    }
                }
            }
        }
    }

    /// Whether the bytes before and after the position are part of a word.
    fn ascii_words_around(&mut self) -> [Val<X>; 2] {
        let (f, at, len) = (&mut *self.f, self.at, self.len);
        let zero = f.constant::<X>(0);
        let has_before = f.compare_x(at, Cond::Ne, zero);
        // Without a byte before it, this looks at the first one, and it doesn't count.
        let before = f.sub_x(at, has_before);
        let before = f.ldrb_at(self.start, before);
        let after = f.ldrb_at(self.start, at);
        // A 0 isn't part of a word.
        let after = f.select_x(at, Cond::Below, len, after, zero);
        let both = f.orr_x(before, after);
        let [before, after, has_before, both] = [before, after, has_before, both].map(|number| f.variable(number));
        self.check_ascii(both);
        let [before, after] = [before, after].map(|byte| bit_of(self.f, byte.fixed(), &ascii_word()));
        [self.f.and_x(before, has_before), after]
    }

    /// The same for characters.
    fn words_around(&mut self, table: &Table) -> [Val<X>; 2] {
        let zero = self.f.constant::<X>(0);
        let (is_before, is_after) = (self.f.variable(zero), self.f.variable(zero));
        let [no_before, end] = self.labels();
        self.f.branch_zero(self.at, no_before);
        let position = self.f.get(self.at);
        let position = self.f.variable(position);
        let back = self.f.place_here();
        let before = self.f.sub_x_imm(position, 1);
        self.f.set(position, before);
        let byte = self.f.ldrb_at(self.start, position);
        let byte = self.f.variable(byte);
        let kind = self.f.and_x_imm(byte, Mask(BitRange { start: 6, len: 2 }));
        let found = self.f.label();
        self.f.branch_x_imm(kind, Cond::Ne, 0x80, found);
        self.f.branch_not_zero(position, back);
        self.f.place(found);
        self.is_word(table, byte, position, is_before);
        self.f.place(no_before);
        self.f.branch_x(self.at, Cond::AboveEq, self.len, end);
        let after = self.f.ldrb_at(self.start, self.at);
        self.f.set(byte, after);
        self.is_word(table, byte, self.at, is_after);
        self.f.place(end);
        [is_before, is_after].map(|is_word| self.f.get(is_word))
    }

    fn is_word(&mut self, table: &Table, first: Var<X>, at: Var<X>, result: Var<X>) {
        let [other, longer, done] = self.labels();
        self.f.branch_x_imm(first, Cond::AboveEq, 0x80, other);
        let bit = bit_of(self.f, first.fixed(), &ascii_word());
        self.f.set(result, bit);
        self.f.jump(done);
        self.f.place(other);
        self.f.branch_x_imm(first, Cond::AboveEq, 0xe0, longer);
        for is_longer in [false, true] {
            if is_longer {
                self.f.jump(done);
                self.f.place(longer);
            }
            let bit = self.is_in(table, first, at, is_longer);
            self.f.set(result, bit);
        }
        self.f.place(done);
    }

    // ---- What to do with a match ----

    fn take_group(&mut self, group: usize, result: [Var<X>; 2]) {
        let f = &mut *self.f;
        let [from, to] = [self.slots[2 * group], self.slots[2 * group + 1]];
        let (address, len) = (f.add_p(self.start, from), f.sub_x(to, from));
        let numbers = text_at(f, len, address);
        result.into_iter().zip(numbers).for_each(|(to, number)| f.set(to, number));
    }

    /// Where a group starts is [`NOWHERE`] if it isn't a part of the match.
    fn branch_if_missing(&mut self, group: usize, to: Label) {
        let nowhere = self.f.constant::<X>(NOWHERE);
        self.f.branch_x(self.slots[2 * group], Cond::Eq, nowhere, to);
    }

    /// See [`Goal::Captures`]. `result` stays as it is if there's no match.
    fn take_groups(&mut self, groups: &[usize], all: bool, strings: Var<P>, result: [Var<X>; 2]) {
        let start = self.f.get(strings);
        let to = self.f.variable(start);
        let append = |f: &mut Builder, byte: u8| {
            let byte = f.constant::<X>(byte as u64);
            f.strb(byte, to, 0);
            let after = f.add_p_imm(to, 1);
            f.set(to, after);
        };
        let mut of_match = |matcher: &mut Self| {
            for group in groups {
                // It comes before the first one as well, where it's skipped in the end.
                append(matcher.f, SEPARATOR);
                let [missing, done] = matcher.labels();
                matcher.branch_if_missing(*group, missing);
                matcher.append_part(to, matcher.slots[2 * group], matcher.slots[2 * group + 1]);
                matcher.f.jump(done);
                matcher.f.place(missing);
                append(matcher.f, MISSING);
                matcher.f.place(done);
            }
        };
        let [none] = self.labels();
        if all {
            let last = self.all_matches(Which::All, &mut |_, _| {}, &mut of_match);
            let nothing = self.f.constant::<X>(NOWHERE);
            self.f.branch_x(last, Cond::Eq, nothing, none);
        } else {
            let [found] = self.labels();
            self.search(found, none);
            self.f.place(found);
            of_match(self);
        }
        let first = self.f.add_p_imm(strings, 1);
        self.f.set(strings, first);
        self.take_new(strings, to, result);
        self.f.place(none);
    }

    /// Appends a part of the string.
    fn append_part(&mut self, to: Var<P>, from: Var<X>, end: Var<X>) {
        let f = &mut *self.f;
        let (address, len) = (f.add_p(self.start, from), f.sub_x(end, from));
        let len = f.variable(len);
        copy(f, address, to.fixed(), len.fixed());
        let after = f.add_p(to, len);
        f.set(to, after);
    }

    /// Appends what takes the place of the match.
    fn append_replacement(&mut self, to: Var<P>, with: &[Part]) {
        for part in with {
            match part {
                Part::Group(group) => self.append_part(to, self.slots[2 * group], self.slots[2 * group + 1]),
                Part::Text(text) => {
                    let (f, bytes) = (&mut *self.f, text.bytes());
                    if bytes.len() <= 16 {
                        let bytes = f.constant::<B16>(from_fn(|i| bytes.get(i).copied().unwrap_or(0)));
                        f.str_q(bytes, to, 0);
                    } else {
                        let (from, len) = (f.constant::<P>(bytes.as_ptr() as u64), f.constant::<X>(bytes.len() as u64));
                        copy(f, from, to.fixed(), len);
                    }
                    let after = f.add_bytes(to, bytes.len());
                    f.set(to, after);
                }
            }
        }
    }

    /// The new string, which starts at `strings`. If it's short, the next one can take its place.
    fn take_new(&mut self, strings: Var<P>, end: Var<P>, result: [Var<X>; 2]) {
        let f = &mut *self.f;
        let len = f.distance(end, strings);
        let numbers = text_at(f, len, strings.fixed());
        result.into_iter().zip(numbers).for_each(|(to, number)| f.set(to, number));
        let longest = f.constant::<X>(SHORT_TEXT as u64);
        let next = f.select_p(len, Cond::Above, longest, end.fixed(), strings.fixed());
        f.set(strings, next);
    }

    /// `result` has the string itself, which it stays if there's no match.
    fn replace_first(&mut self, with: &[Part], strings: Var<P>, result: [Var<X>; 2]) {
        let [found, end] = self.labels();
        self.search(found, end);
        self.f.place(found);
        if let [Part::Group(group)] = with {
            // If the match is all of the string, nothing has to be copied.
            let is_part = self.f.label();
            self.f.branch_not_zero(self.slots[0], is_part);
            self.f.branch_x(self.slots[1], Cond::Ne, self.len, is_part);
            self.take_group(*group, result);
            self.f.jump(end);
            self.f.place(is_part);
        }
        let to = self.f.get(strings);
        let to = self.f.variable(to);
        let zero = self.f.constant::<X>(0);
        let start = self.f.variable(zero);
        self.append_part(to, start, self.slots[0]);
        self.append_replacement(to, with);
        self.append_part(to, self.slots[1], self.len);
        self.take_new(strings, to, result);
        self.f.place(end);
    }

    fn replace_all(&mut self, with: &[Part], which: Which, strings: Var<P>, result: [Var<X>; 2]) {
        let [end] = self.labels();
        // Up to where everything is copied.
        let zero = self.f.constant::<X>(0);
        let done = self.f.variable(zero);
        let to = self.f.get(strings);
        let to = self.f.variable(to);
        let mut skip = |matcher: &mut Self, start: Var<X>| {
            matcher.append_part(to, done, start);
            let position = matcher.f.get(start);
            matcher.f.set(done, position);
        };
        let mut replace = |matcher: &mut Self| {
            let stop = matcher.f.get(matcher.slots[1]);
            matcher.f.set(done, stop);
            matcher.append_replacement(to, with);
        };
        let last = self.all_matches(which, &mut skip, &mut replace);
        let nothing = self.f.constant::<X>(NOWHERE);
        self.f.branch_x(last, Cond::Eq, nothing, end);
        self.append_part(to, done, self.len);
        self.take_new(strings, to, result);
        self.f.place(end);
    }

    /// Runs code for each of the matches. Before it looks at one, there's code that gets its start. Returns where the last one ends, or [`NOWHERE`].
    fn all_matches(&mut self, which: Which, before: &mut dyn FnMut(&mut Self, Var<X>), of_match: &mut dyn FnMut(&mut Self)) -> Var<X> {
        let [found, none] = self.labels();
        let program = &self.version.program;
        let nothing = self.f.constant::<X>(NOWHERE);
        let last = self.f.variable(nothing);
        let last_start = self.start_string(none);
        let first = self.f.label();
        self.f.jump(first);
        let again = self.f.place_here();
        if self.version.has_bitmap {
            self.forget_start();
        }
        self.f.place(first);
        self.search_from(found, none, last_start);

        self.f.place(found);
        let [start, stop] = [self.slots[0], self.slots[1]];
        before(self, start);
        let can_be_empty = shortest(program) == 0;
        if can_be_empty {
            // Right after another match, an empty one doesn't count. Then the search goes on after the next character.
            let [counts, skips] = self.labels();
            self.f.branch_x(start, Cond::Ne, stop, counts);
            if which == Which::Separators {
                self.f.branch_zero(stop, skips);
                self.f.branch_x(stop, Cond::Eq, self.len, none);
            }
            self.f.branch_x(stop, Cond::Ne, last, counts);
            self.f.place(skips);
            self.f.branch_x(start, Cond::AboveEq, self.len, none);
            let byte = self.f.ldrb_at(self.start, start);
            let size = self.size_of_char(byte);
            let after = self.f.add_x(start, size);
            let after = self.f.select_x(after, Cond::Below, self.len, after, self.len);
            self.f.set(self.from, after);
            self.f.jump(again);
            self.f.place(counts);
        }
        of_match(self);
        for position in [self.from, last] {
            let end = self.f.get(stop);
            self.f.set(position, end);
        }
        if can_be_empty { self.f.jump(again) } else { self.f.branch_x(stop, Cond::Below, self.len, again) }
        self.f.place(none);
        last
    }
}

fn ascii_word() -> ByteSet {
    from_fn(|byte| (byte as u8).is_ascii_alphanumeric() || byte as u8 == b'_')
}

/// Four bits for each byte of a mask.
fn nibbles(f: &mut Builder, mask: Val<B16>) -> Val<X> {
    let all = f.nibbles_16b(mask);
    f.fmov_x_d(all)
}

/// 1 if the byte is one of these, or 0.
fn bit_of(f: &mut Builder, byte: Val<X>, wanted: &ByteSet) -> Val<X> {
    let words: [u64; 4] = from_fn(|word| (0..64).fold(0, |bits, i| bits | (wanted[word * 64 + i] as u64) << i));
    let mut bits = f.constant::<X>(words[3]);
    for i in (0..3).rev() {
        // Often, there's nothing else after these.
        if words[i..].iter().all(|word| *word == words[i]) {
            bits = f.constant::<X>(words[i]);
            continue;
        }
        let (end, word) = (f.constant::<X>(64 * (i as u64 + 1)), f.constant::<X>(words[i]));
        bits = f.select_x(byte, Cond::Below, end, word, bits);
    }
    let bit = f.lsr_x_by(bits, byte);
    f.and_x_imm(bit, Mask(BitRange { start: 0, len: 1 }))
}

/// The bytes that aren't ASCII. As signed numbers, they are negative.
fn negative(f: &mut Builder, bytes: Val<B16>) -> Val<B16> {
    let zero = f.constant::<B16>([0; 16]);
    f.cmgt_16b(zero, bytes)
}

/// Whether [`members`] finds these with only a few instructions.
fn is_easy(wanted: &ByteSet) -> bool {
    let all: Vec<u8> = (0..0x80).filter(|byte| wanted[*byte as usize]).collect();
    all.len() <= 2 || [0, 0x20].iter().any(|fold| fold_range(wanted, &all, *fold).is_some())
}

/// The first and last of these bytes if they are all those between them, once the bits in `fold` are set.
fn fold_range(wanted: &ByteSet, all: &[u8], fold: u8) -> Option<(u8, u8)> {
    let (from, to) = (all[0] | fold, all[all.len() - 1] | fold);
    (0..0x80u8).all(|byte| (from..=to).contains(&(byte | fold)) == wanted[byte as usize]).then_some((from, to))
}

/// For each high half of a byte, which low halves are wanted, as long as there are at most 8 different ones. Then a byte is wanted if
/// the first number, by its low half, and the second one, by its high half, have a bit in common.
///
/// This is only for bytes that aren't all ASCII, and that don't have all others.
fn rows(wanted: &ByteSet) -> Option<[[u8; 16]; 2]> {
    if !has_others(wanted) || !wanted[0x80..].contains(&false) {
        return None;
    }
    let mut different: Vec<&[bool]> = vec![];
    let (mut low, mut high) = ([0; 16], [0; 16]);
    for (row, high) in wanted.chunks(16).zip(&mut high).filter(|(row, _)| row.contains(&true)) {
        let number = different.iter().position(|other| *other == row).unwrap_or_else(|| {
            different.push(row);
            different.len() - 1
        });
        *high = 1u8.checked_shl(number as u32)?;
        row.iter().zip(&mut low).filter(|(is_wanted, _)| **is_wanted).for_each(|(_, low)| *low |= *high);
    }
    Some([low, high])
}

fn look_up_halves(f: &mut Builder, bytes: Val<B16>, [of_low, of_high]: [[u8; 16]; 2]) -> Val<B16> {
    let (of_low, of_high, half) = (f.constant::<B16>(of_low), f.constant::<B16>(of_high), f.constant::<B16>([0x0f; 16]));
    let (low, high) = (f.and(bytes, half), f.ushr_16b(bytes, 4));
    let (low, high) = (f.tbl_16b(of_low, low), f.tbl_16b(of_high, high));
    f.cmtst_16b(low, high)
}

/// All bits of a byte are set if it's one of these. If any that isn't ASCII is wanted, all of them can count, unless [`rows`] can
/// tell them apart.
pub fn members(f: &mut Builder, bytes: Val<B16>, wanted: &ByteSet) -> Val<B16> {
    if wanted[..0x80] == [true; 0x80] && wanted[0x80..0xc0] == [false; 0x40] && wanted[0xc0..] == [true; 0x40] {
        // As signed numbers, all others are up to this one.
        let last_other = f.constant::<B16>([0xbf; 16]);
        return f.cmgt_16b(bytes, last_other);
    }
    if let Some(rows) = rows(wanted) {
        return look_up_halves(f, bytes, rows);
    }
    let is_free = |high: usize| !wanted[high << 4..][..16].contains(&true);
    let free = (0..8).find(|high| is_free(*high));
    if has_others(wanted) {
        let ascii: ByteSet = from_fn(|byte| byte < 0x80 && wanted[byte]);
        let other: ByteSet = from_fn(|byte| byte < 0x80 && !wanted[byte]);
        if is_easy(&other) || !is_easy(&ascii) && free.is_none() {
            let others = members(f, bytes, &other);
            return f.not_q(others).cast();
        }
        if is_easy(&ascii) {
            let (ascii, others) = (members(f, bytes, &ascii), negative(f, bytes));
            return f.orr(ascii, others);
        }
    }
    let all: Vec<u8> = (0..0x80).filter(|byte| wanted[*byte as usize]).collect();
    if let [] | [_] | [_, _] = all[..] {
        let equal = all.iter().map(|byte| {
            let byte = f.constant::<B16>([*byte; 16]);
            f.cmeq_16b(bytes, byte)
        });
        let equal: Vec<Val<B16>> = equal.collect();
        return equal.into_iter().reduce(|a, b| f.orr(a, b)).unwrap_or_else(|| f.constant([0; 16]));
    }
    // A single range, perhaps for letters in both cases.
    for fold in [0, 0x20] {
        if !has_others(wanted) && let Some((from, to)) = fold_range(wanted, &all, fold) {
            let mut bytes = bytes;
            if fold != 0 {
                let fold = f.constant::<B16>([fold; 16]);
                bytes = f.orr(bytes, fold);
            }
            let (from, size) = (f.constant::<B16>([from; 16]), f.constant::<B16>([to - from + 1; 16]));
            let distance = f.sub_16b(bytes, from);
            return f.cmhi_16b(size, distance);
        }
    }
    // The low half of a byte tells for which high halves it's a member.
    // All others share the bit of a high half that has no members.
    let others = free.filter(|_| has_others(wanted)).map_or(0, |free| 1 << free);
    let of_low = from_fn(|low| (0..8).fold(others, |bits, high| bits | (wanted[high << 4 | low] as u8) << high));
    let of_high = from_fn(|high| match 1 << (high % 8) {
        _ if high >= 8 => others,
        bit if bit == others => 0,
        bit => bit,
    });
    look_up_halves(f, bytes, [of_low, of_high])
}
