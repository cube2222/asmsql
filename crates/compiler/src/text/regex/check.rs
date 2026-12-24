//! Finds out which patterns could take too long if generated code only tried one way after the other.
//!
//! Most patterns can't. They look at each byte of a string only a few times, whatever is in there. For the others, a
//! bitmap remembers which ways have failed already, so that nothing is tried twice. If it isn't clear, it's better to
//! have one, because it only costs some time, and a pattern such as `(a+)+$` would never end without it.

use super::program::{At, Inst, Program, bytes_of, overlaps};

/// If there are more ways to match the same string, their number may grow with each part of the pattern.
const MOST_WAYS: usize = 32;

/// Whether an instruction has several options, and what comes next doesn't tell which one is right.
pub fn is_open(program: &Program, at: At) -> bool {
    match &program.insts[at] {
        // After that one, nobody comes back.
        Inst::Choice { first, .. } if program.is_certain(*first) => false,
        Inst::Choice { first, second } => program.first(*first).overlaps(&program.first(*second)),
        Inst::Run { min, max, .. } if *max == Some(*min) => false,
        // If there was another character for it, what comes next can't start there.
        Inst::Run { set, next, .. } => !program.is_certain(*next) && overlaps(&bytes_of(set), &program.first(*next).bytes),
        _ => false,
    }
}

/// How long it takes to try everything from an instruction on.
#[derive(Clone, Copy)]
struct Cost {
    /// Whether that depends on the length of the string.
    is_linear: bool,
    ways: usize,
}

struct Checker<'a> {
    program: &'a Program,
    is_open: Vec<bool>,
    in_loop: Vec<bool>,
    costs: Vec<Option<Option<Cost>>>,
}

/// `is_anchored` is whether a match can only start in one place. Otherwise, `skips_runs` is whether one that starts with a
/// run is only tried where the run does.
pub fn needs_bitmap(program: &Program, is_anchored: bool, skips_runs: bool) -> bool {
    let all = 0..program.insts.len();
    let is_open = all.clone().map(|at| is_open(program, at)).collect();
    let in_loop = in_loops(program);
    // A loop could go on forever if nothing has to be in there.
    let is_empty_loop = |at: At| !program.insts[at].needs_character() && program.insts[at].next().into_iter().any(|next| program.can_be_empty(next, at));
    if all.clone().any(|at| in_loop[at] && is_empty_loop(at)) {
        return true;
    }
    let mut checker = Checker { program, is_open, in_loop, costs: vec![None; program.insts.len()] };
    if all.clone().any(|at| checker.in_loop[at] && checker.is_open[at]) || checker.cost(program.start).is_none() {
        return true;
    }
    // Then a single attempt is fine. But if there are many of them, they shouldn't look at the same part of the string.
    !is_anchored && all.clone().any(|at| checker.can_fail_late(at)) && !checker.is_spread(program.start, &mut vec![], skips_runs, &mut 1000)
}

/// Which instructions can come again after some others.
pub fn in_loops(program: &Program) -> Vec<bool> {
    (0..program.insts.len()).map(|at| program.insts[at].next().into_iter().any(|next| reaches(program, next, at))).collect()
}

fn reaches(program: &Program, from: At, to: At) -> bool {
    let (mut seen, mut left) = (vec![false; program.insts.len()], vec![from]);
    while let Some(at) = left.pop() {
        if at == to {
            return true;
        }
        if !std::mem::replace(&mut seen[at], true) {
            left.extend(program.insts[at].next());
        }
    }
    false
}

fn is_endless(inst: &Inst) -> bool {
    matches!(inst, Inst::Run { max: None, .. })
}

impl Checker<'_> {
    /// `None` if it could be more than linear.
    fn cost(&mut self, at: At) -> Option<Cost> {
        if let Some(known) = self.costs[at] {
            return known;
        }
        let cost = self.new_cost(at).filter(|cost| cost.ways <= MOST_WAYS);
        self.costs[at] = Some(cost);
        cost
    }

    fn new_cost(&mut self, at: At) -> Option<Cost> {
        if self.in_loop[at] {
            // Nothing in there is open, so there's only one way through all of it.
            let (mut seen, mut left, mut ways) = (vec![false; self.program.insts.len()], vec![at], 1);
            while let Some(at) = left.pop() {
                if !self.in_loop[at] {
                    ways = ways.max(self.cost(at)?.ways);
                } else if !std::mem::replace(&mut seen[at], true) {
                    left.extend(self.program.insts[at].next());
                }
            }
            return Some(Cost { is_linear: true, ways });
        }
        let (inst, is_open) = (&self.program.insts[at], self.is_open[at]);
        match inst {
            Inst::End => Some(Cost { is_linear: false, ways: 1 }),
            Inst::Choice { first, second } => {
                let [a, b] = [self.cost(*first)?, self.cost(*second)?];
                Some(Cost { is_linear: a.is_linear || b.is_linear, ways: if is_open { a.ways + b.ways } else { a.ways.max(b.ways) } })
            }
            Inst::Run { min, max, next, .. } => {
                let Cost { is_linear, ways } = self.cost(*next)?;
                match max {
                    // What comes next is tried in many places.
                    None if is_open => (!is_linear).then_some(Cost { is_linear: true, ways }),
                    None => Some(Cost { is_linear: true, ways }),
                    Some(max) if is_open => Some(Cost { is_linear, ways: ways * (max - min + 1) }),
                    Some(_) => Some(Cost { is_linear, ways }),
                }
            }
            Inst::Bytes { next, .. } | Inst::Set { next, .. } | Inst::Slot { next, .. } | Inst::At { next, .. } => self.cost(*next),
        }
    }

    /// Whether a match can fail after this has looked at any number of characters.
    fn can_fail_late(&self, at: At) -> bool {
        let inst = &self.program.insts[at];
        self.in_loop[at] || is_endless(inst) && inst.next().into_iter().any(|next| !self.program.is_certain(next))
    }

    /// Whether attempts that start in different places never look at the same part of the string, apart from a few characters.
    ///
    /// That's certain if something before each run can't be part of the run. If another attempt reaches the same run, it
    /// has that before the run as well, so the first run ended there.
    fn is_spread(&self, at: At, before: &mut Vec<[bool; 256]>, starts_with_run: bool, left: &mut usize) -> bool {
        if self.in_loop[at] || *left == 0 {
            return false;
        }
        *left -= 1;
        let len = before.len();
        let inst = &self.program.insts[at];
        let mut after_run = vec![];
        let result = match inst {
            Inst::End => true,
            Inst::Run { set, next, .. } if is_endless(inst) => {
                let bytes = bytes_of(set);
                (starts_with_run || before.iter().any(|before| !overlaps(before, &bytes))) && self.is_spread(*next, &mut after_run, false, left)
            }
            Inst::Choice { first, second } => self.is_spread(*first, before, false, left) && self.is_spread(*second, before, false, left),
            Inst::Slot { next, .. } => self.is_spread(*next, before, starts_with_run, left),
            Inst::At { next, .. } => self.is_spread(*next, before, false, left),
            Inst::Bytes { bytes, next } => {
                before.extend(bytes.iter().map(|range| std::array::from_fn(|byte| range.contains(byte as u8))));
                self.is_spread(*next, before, false, left)
            }
            Inst::Set { set, next } | Inst::Run { set, min: 1.., next, .. } => {
                before.push(bytes_of(set));
                self.is_spread(*next, before, false, left)
            }
            Inst::Run { next, .. } => self.is_spread(*next, before, false, left),
        };
        before.truncate(len);
        result
    }
}

