//! Register allocation, in two steps.
//!
//! 1. **Variables and constants** each get a home: a register that is theirs in all blocks where
//!    they are alive, or a place in memory. The ones used most, counting loops, choose first, and
//!    they leave enough registers for the temporaries of each block. Blocks that rarely run don't
//!    count as loops.
//! 2. **Temporaries** share what's left in their block, in one pass from top to bottom. If they run
//!    out, the one whose next use is furthest away moves to the stack.
//!
//! A temporary that is only used to set a variable goes straight to the variable's register, so
//! `sum = sum + x` takes a single instruction.

use crate::{
    func::{Block, Code, Function, Lifetime, as_move, copy},
    inst::{Inst, MAX_INPUTS, MAX_OUTPUTS, Output},
    operand::{Class, Label, Literal, Physical, Register, Slot, Virtual},
};

/// A function with physical registers, ready to be encoded.
pub struct Allocated {
    pub code: Code<Physical>,
}

impl std::fmt::Display for Allocated {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.code.fmt(f)
    }
}

/// A set of physical registers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Pool(u64);

const GENERAL: Pool = Pool(0xffff_ffff);
const VECTOR: Pool = Pool(0xffff_ffff << 32);
/// The ones that a function has to restore: `x19` to `x28`, and `v8` to `v15`.
const SAVED: Pool = Pool(0x1ff8_0000 | 0xff00 << 32);

impl Pool {
    const NONE: Pool = Pool(0);

    /// Everything that isn't reserved. Apple keeps `x18` for itself, `x29` is the frame pointer,
    /// and `x30` the return address.
    pub const ALL: Pool = Pool(0x1ffb_ffff | VECTOR.0);

    /// The first `n` registers of each class. At least 6 are needed.
    pub fn first(n: u32) -> Pool {
        assert!(n >= 6);
        Pool(Pool::ALL.0 & (((1 << n) - 1) * (1 | 1 << 32)))
    }

    fn of(class: Class) -> Pool {
        if class == Class::General { GENERAL } else { VECTOR }
    }

    fn one(r: Physical) -> Pool {
        Pool(1 << r.index())
    }

    fn and(self, other: Pool) -> Pool {
        Pool(self.0 & other.0)
    }

    fn without(self, other: Pool) -> Pool {
        Pool(self.0 & !other.0)
    }

    fn add(&mut self, other: Pool) {
        self.0 |= other.0;
    }

    fn remove(&mut self, other: Pool) {
        self.0 &= !other.0;
    }

    fn contains(self, r: Physical) -> bool {
        self.0 >> r.index() & 1 == 1
    }

    fn len(self) -> u32 {
        self.0.count_ones()
    }

    fn iter(self) -> impl Iterator<Item = Physical> {
        (0..64).filter(move |i| self.0 >> i & 1 == 1).map(|i| {
            let class = if i < 32 { Class::General } else { Class::Vector };
            Physical::new(class, i as u8 % 32)
        })
    }

    /// Prefers registers that don't have to be restored.
    fn pick(self) -> Option<Physical> {
        self.without(SAVED).iter().next().or_else(|| self.iter().next())
    }
}

/// A set of blocks or registers.
#[derive(Clone, PartialEq)]
struct Set(Vec<u64>);

impl Set {
    fn new(len: usize) -> Self {
        Set(vec![0; len.div_ceil(64)])
    }

    fn insert(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }

    fn remove(&mut self, i: usize) {
        self.0[i / 64] &= !(1 << (i % 64));
    }

    fn contains(&self, i: usize) -> bool {
        self.0[i / 64] >> (i % 64) & 1 == 1
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|w| *w == 0)
    }

    fn intersects(&self, other: &Set) -> bool {
        self.0.iter().zip(&other.0).any(|(a, b)| a & b != 0)
    }

    fn add_all(&mut self, other: &Set) {
        self.0.iter_mut().zip(&other.0).for_each(|(a, b)| *a |= b);
    }

    fn iter(&self) -> impl Iterator<Item = usize> {
        (0..self.0.len() * 64).filter(|&i| self.contains(i))
    }
}

const NEVER: u32 = u32::MAX;

/// The largest stack frame, limited by how far loads and stores of 64 bits reach.
pub const MAX_SLOTS: usize = 4096;

/// What the backward pass found out about an instruction. Positions count all instructions.
#[derive(Clone, Copy)]
struct Note {
    /// The next use of each input and output, after this instruction.
    inputs: [u32; MAX_INPUTS],
    outputs: [u32; MAX_OUTPUTS],
    /// Nothing uses its outputs.
    dead: bool,
    /// The variable that its output is for.
    merge: Option<Virtual>,
}

struct Analysis {
    /// By block and instruction.
    notes: Vec<Vec<Note>>,
    /// For each variable and constant, the blocks where it's alive.
    alive: Vec<Set>,
    /// How often each variable and constant is used, counting loops.
    weights: Vec<u64>,
    /// For each block and class, how many registers its temporaries need at once.
    pressure: Vec<[u32; 2]>,
    /// For each block and class, the most registers used by a single instruction.
    widest: Vec<[u32; 2]>,
}

/// How deep each block is nested in loops, which are recognized by their jumps back.
fn depths(code: &Code<Virtual>) -> Vec<u32> {
    let mut ends = vec![0; code.blocks.len()];
    for (i, block) in code.blocks.iter().enumerate() {
        for start in block.insts.iter().filter_map(|inst| inst.target()).map(|to| code.position(to)) {
            if start <= i {
                ends[start] = i + 1;
            }
        }
    }
    let mut depths = vec![0; code.blocks.len()];
    for (start, &end) in ends.iter().enumerate().filter(|(_, end)| **end > 0) {
        depths[start..end].iter_mut().for_each(|d| *d += 1);
    }
    depths
}

fn analyze(function: &Function) -> Analysis {
    let Function { code, registers } = function;
    let (blocks, count) = (code.blocks.len(), registers.len());
    let class = |r: Virtual| registers[r.index()].class as usize;
    let temporary = |r: Virtual| registers[r.index()].lifetime == Lifetime::Temporary;

    let depths = depths(code);
    let mut notes: Vec<Vec<Note>> = vec![vec![]; blocks];
    let mut weights = vec![0; count];
    let mut pressure = vec![[0; 2]; blocks];
    let mut widest = vec![[0; 2]; blocks];
    // Variables that a block uses before setting them, or mentions.
    let mut used = vec![Set::new(count); blocks];
    let mut mentioned = vec![Set::new(count); blocks];
    // Where each block can go on, and the variables that it sets before that.
    let mut exits: Vec<Vec<(usize, Set)>> = vec![vec![]; blocks];

    let mut next = vec![NEVER; count];
    let mut next_jump = NEVER;
    let mut end = code.blocks.iter().map(|b| b.insts.len() as u32).sum::<u32>();
    let (mut inputs, mut outputs) = (vec![], vec![]);

    for b in (0..blocks).rev() {
        let insts = &code.blocks[b].insts;
        let start = end - insts.len() as u32;
        let weight = if code.blocks[b].is_rare { 1 } else { 8u64.pow(depths[b].min(8)) };
        let mut alive = [0; 2];
        if b + 1 < blocks && !insts.last().is_some_and(|inst| inst.is_end()) {
            exits[b].push((b + 1, Set::new(count)));
        }
        for (i, inst) in insts.iter().enumerate().rev() {
            let at = start + i as u32;
            inst.inputs(&mut inputs);
            inst.outputs(&mut outputs);
            let mut note = Note { inputs: [NEVER; MAX_INPUTS], outputs: [NEVER; MAX_OUTPUTS], dead: false, merge: None };
            let unused = |o: &Output<Virtual>| temporary(o.register) && next[o.register.index()] == NEVER;
            if !outputs.is_empty() && outputs.iter().all(unused) && !inst.saturates() && inst.target().is_none() {
                note.dead = true;
                notes[b].push(note);
                continue;
            }

            for (o, output) in outputs.iter().enumerate() {
                note.outputs[o] = next[output.register.index()];
            }
            if let [output] = outputs[..]
                && temporary(output.register)
                && let Some(user) = insts.get((note.outputs[0] - start) as usize)
                && let Some((_, variable)) = as_move(*user)
                && !temporary(variable)
                // The move is the only use, and until then nothing can see the variable's old value.
                && notes[b][insts.len() - 1 - (note.outputs[0] - start) as usize].inputs[0] == NEVER
                && next[variable.index()] == note.outputs[0]
                && next_jump > note.outputs[0]
                && inst.target().is_none()
                // An overwritten input is copied to the output first, so the others must survive that.
                && (output.overwrites.is_none_or(|o| o == variable) || !inputs.contains(&variable))
            {
                note.merge = Some(variable);
            }

            let mut wide = [0; 2];
            for output in &outputs {
                let r = output.register;
                wide[class(r)] += 1;
                if temporary(r) {
                    alive[class(r)] += (next[r.index()] == NEVER) as u32;
                } else {
                    weights[r.index()] += weight;
                    mentioned[b].insert(r.index());
                    exits[b].iter_mut().for_each(|(_, set)| set.insert(r.index()));
                    used[b].remove(r.index());
                    next[r.index()] = at;
                }
            }
            (0..2).for_each(|c| pressure[b][c] = pressure[b][c].max(alive[c]));
            outputs.iter().filter(|o| temporary(o.register)).for_each(|o| alive[class(o.register)] -= 1);

            if let Some(target) = inst.target() {
                next_jump = at;
                exits[b].push((code.position(target), Set::new(count)));
            }

            for (i, input) in inputs.iter().enumerate() {
                note.inputs[i] = next[input.index()];
            }
            for &r in &inputs {
                wide[class(r)] += 1;
                if temporary(r) {
                    alive[class(r)] += (next[r.index()] == NEVER) as u32;
                } else {
                    weights[r.index()] += weight;
                    mentioned[b].insert(r.index());
                    used[b].insert(r.index());
                }
                next[r.index()] = at;
            }
            let copies = |o: &Output<Virtual>| {
                let input = o.overwrites.map(|r| (r, note.inputs[inputs.iter().position(|i| *i == r).unwrap()]));
                input.is_some_and(|(r, next)| !temporary(r) || next != NEVER)
            };
            for c in 0..2 {
                let extra = outputs.iter().any(|o| class(o.register) == c && copies(o)) as u32;
                pressure[b][c] = pressure[b][c].max(alive[c] + extra);
                widest[b][c] = widest[b][c].max(wide[c]);
            }
            notes[b].push(note);
        }
        notes[b].reverse();
        end = start;
    }

    // The usual fixed point: what's alive at the start of a block is alive wherever that comes next, until it's set.
    let mut at_start = used;
    let mut is_done = false;
    while !is_done {
        is_done = true;
        for b in (0..blocks).rev() {
            let mut now = at_start[b].clone();
            for (next, set) in &exits[b] {
                mentioned[b].add_all(&at_start[*next]);
                now.0.iter_mut().zip(&at_start[*next].0).zip(&set.0).for_each(|((now, next), set)| *now |= next & !set);
            }
            is_done &= now == at_start[b];
            at_start[b] = now;
        }
    }
    let mut alive = vec![Set::new(blocks); count];
    for b in 0..blocks {
        mentioned[b].add_all(&at_start[b]);
        mentioned[b].iter().for_each(|r| alive[r].insert(b));
    }
    Analysis { notes, alive, weights, pressure, widest }
}

/// How many slots a value takes.
fn width(class: Class) -> u32 {
    if class == Class::Vector { 2 } else { 1 }
}

/// The next one that's free, if everything before `end` is taken.
fn next_slot(end: &mut u32, class: Class) -> Slot {
    let slot = end.next_multiple_of(width(class));
    *end = slot + width(class);
    Slot(slot)
}

/// Among how many of the last slots one is searched that's free where a variable is alive. Looking at all of them would take too long.
const SHARED_SLOTS: usize = 64;

/// Where a variable or constant always is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Home {
    /// It isn't used, or it's a temporary.
    None,
    Register(Physical),
    Slot(Slot),
    Literal(Literal),
}

/// Also returns the number of slots used.
fn homes(function: &Function, analysis: &Analysis, pool: Pool) -> (Vec<Home>, u32) {
    // Keeping something in memory takes additional registers for loading it, which are only set
    // aside once that turns out to be necessary.
    let mut in_memory = [false; 2];
    loop {
        let (homes, slots) = try_homes(function, analysis, pool, in_memory);
        let mut now = in_memory;
        for (home, info) in homes.iter().zip(&function.registers) {
            now[info.class as usize] |= matches!(home, Home::Slot(_) | Home::Literal(_));
        }
        if now == in_memory {
            return (homes, slots);
        }
        in_memory = now;
    }
}

fn try_homes(function: &Function, analysis: &Analysis, pool: Pool, in_memory: [bool; 2]) -> (Vec<Home>, u32) {
    let blocks = function.code.blocks.len();
    let parameter = |r: usize| {
        let number = function.code.parameters.iter().position(|p| p.index() == r)?;
        Some(Physical::new(Class::General, number as u8))
    };
    let mut order: Vec<usize> = (0..function.registers.len()).filter(|&r| !analysis.alive[r].is_empty()).collect();
    order.sort_by_key(|&r| std::cmp::Reverse(analysis.weights[r]));

    // How many registers are left for variables in each block.
    let mut left: Vec<[i64; 2]> = (0..blocks)
        .map(|b| {
            [Class::General, Class::Vector].map(|class| {
                let (c, all) = (class as usize, pool.and(Pool::of(class)).len());
                let pressure = analysis.pressure[b][c];
                let reserved = if in_memory[c] { (pressure + 1).max(analysis.widest[b][c]) } else { pressure };
                all as i64 - reserved as i64
            })
        })
        .collect();
    // Parameters can only stay in the register they arrive in, so nothing else may take it.
    let mut busy = vec![Set::new(blocks); 64];
    let mut arriving = vec![None; 64];
    for &r in &order {
        if let Some(register) = parameter(r) {
            arriving[register.index()] = Some(r);
        }
    }

    // Where each slot is in use.
    let mut slots: Vec<Set> = vec![];
    let mut homes = vec![Home::None; function.registers.len()];
    for r in order {
        let info = function.registers[r];
        let alive = &analysis.alive[r];
        let fits = alive.iter().all(|b| left[b][info.class as usize] > 0);
        let is_free = |p: &Physical| {
            let arriving = arriving[p.index()].is_some_and(|other| other != r && analysis.alive[other].intersects(alive));
            !arriving && !busy[p.index()].intersects(alive)
        };
        let candidates = pool.and(Pool::of(info.class));
        let register = match parameter(r) {
            _ if !fits => None,
            Some(own) => candidates.contains(own).then_some(own),
            None => candidates.without(SAVED).iter().find(is_free).or_else(|| candidates.iter().find(is_free)),
        };
        if let Some(own) = parameter(r) {
            arriving[own.index()] = None;
        }
        homes[r] = match (register, info.lifetime) {
            (Some(register), _) => {
                busy[register.index()].add_all(alive);
                alive.iter().for_each(|b| left[b][info.class as usize] -= 1);
                Home::Register(register)
            }
            (None, Lifetime::Constant(literal)) => Home::Literal(literal),
            (None, _) => {
                // Code that does the same for each of many columns has variables that are only alive for one of them, so these can share. The first slots are for those that are alive
                // everywhere, which nothing can share.
                let mut taken = alive.clone();
                if parameter(r).is_some() {
                    // They are stored when the function starts, also if nobody reads them.
                    taken.insert(0);
                }
                let width = width(info.class) as usize;
                let first = slots.len().saturating_sub(SHARED_SLOTS).next_multiple_of(width);
                let shared = (first..slots.len()).step_by(width).find(|slot| slots.get(*slot..slot + width).is_some_and(|all| all.iter().all(|slot| !slot.intersects(&taken))));
                let slot = shared.unwrap_or(slots.len().next_multiple_of(width));
                slots.resize(slots.len().max(slot + width), Set::new(blocks));
                slots[slot..slot + width].iter_mut().for_each(|slot| slot.add_all(&taken));
                Home::Slot(Slot(slot as u32))
            }
        };
    }
    (homes, slots.len() as u32)
}

/// Where a temporary currently is.
#[derive(Clone, Copy, Default)]
struct Place {
    register: Option<Physical>,
    /// Set once it has been stored. It's still valid when the temporary is back in a register.
    slot: Option<Slot>,
    next_use: u32,
}

/// Walks through the code and replaces the registers.
struct Rewriter<'a> {
    function: &'a Function,
    homes: &'a [Home],
    places: Vec<Place>,
    /// The registers that temporaries can use in this block, and the ones that are free now.
    available: Pool,
    free: Pool,
    holders: [Option<Virtual>; 64],
    insts: Vec<Inst<Physical>>,
    /// Slots used so far in this block, and the most in any block.
    slots: u32,
    frame: u32,
    touched: Pool,
}

impl Rewriter<'_> {
    fn class(&self, r: Virtual) -> Class {
        self.function.registers[r.index()].class
    }

    /// Finds a register for a temporary, moving another one to the stack if necessary.
    fn take(&mut self, class: Class, except: Pool) -> Physical {
        let register = self.free.and(Pool::of(class)).without(except).pick().unwrap_or_else(|| self.evict(class, except));
        self.free.remove(Pool::one(register));
        self.touched.add(Pool::one(register));
        register
    }

    fn evict(&mut self, class: Class, except: Pool) -> Physical {
        let candidates = self.available.and(Pool::of(class)).without(except).without(self.free);
        let next_use = |r: &Physical| self.places[self.holders[r.index()].unwrap().index()].next_use;
        let register = candidates.iter().filter(|r| self.holders[r.index()].is_some()).max_by_key(next_use);
        let register = register.expect("an instruction doesn't need more registers than there are");
        let holder = self.holders[register.index()].take().unwrap();
        if self.places[holder.index()].slot.is_none() {
            let slot = next_slot(&mut self.slots, class);
            self.frame = self.frame.max(self.slots);
            self.insts.push(store(register, slot, class));
            self.places[holder.index()].slot = Some(slot);
        }
        self.places[holder.index()].register = None;
        register
    }

    fn release(&mut self, register: Physical) {
        self.holders[register.index()] = None;
        // Not if it belongs to a variable that the temporary was merged with.
        self.free.add(Pool::one(register).and(self.available));
    }

    fn inst(&mut self, inst: Inst<Virtual>, note: &Note, inputs: &[Virtual], outputs: &[Output<Virtual>]) {
        // Inputs that are in a register have to stay there while the others are loaded.
        let mut registers: Vec<Option<Physical>> = Vec::with_capacity(MAX_INPUTS);
        registers.extend(inputs.iter().map(|r| match self.homes[r.index()] {
            Home::Register(register) => Some(register),
            _ => self.places[r.index()].register,
        }));
        let mut in_use = Pool::NONE;
        registers.iter().flatten().for_each(|r| in_use.add(Pool::one(*r)));
        for i in 0..inputs.len() {
            if registers[i].is_some() {
                continue;
            }
            let (r, class) = (inputs[i], self.class(inputs[i]));
            if let Some(earlier) = inputs[..i].iter().position(|other| *other == r) {
                registers[i] = registers[earlier];
                continue;
            }
            let register = self.take(class, in_use);
            in_use.add(Pool::one(register));
            registers[i] = Some(register);
            self.insts.push(match self.homes[r.index()] {
                Home::Slot(slot) => load(register, slot, class),
                Home::Literal(from) if class == Class::General => Inst::ldr_x_literal { from, t: register },
                Home::Literal(from) => Inst::ldr_q_literal { from, t: register },
                _ => {
                    self.places[r.index()].register = Some(register);
                    self.holders[register.index()] = Some(r);
                    load(register, self.places[r.index()].slot.expect("temporaries are set before they're used"), class)
                }
            });
        }
        let registers: Vec<Physical> = registers.into_iter().flatten().collect();

        for (i, r) in inputs.iter().enumerate() {
            self.places[r.index()].next_use = note.inputs[i];
            let temporary = self.homes[r.index()] == Home::None;
            let loaded = matches!(self.homes[r.index()], Home::Slot(_) | Home::Literal(_));
            if temporary && note.inputs[i] == NEVER || loaded {
                self.release(registers[i]);
            }
        }

        if let Some((_, variable)) = as_move(inst)
            && let Home::Slot(slot) = self.homes[variable.index()]
        {
            self.insts.push(store(registers[0], slot, self.class(variable)));
            return;
        }
        if let Inst::ret { .. } = inst {
            let result = Physical::new(Class::General, 0);
            if registers[0] != result {
                self.insts.push(copy(registers[0], result, Class::General));
            }
            self.insts.push(Inst::ret { v: result });
            return;
        }

        let mut results = Vec::with_capacity(MAX_OUTPUTS);
        for output in outputs {
            let class = self.class(output.register);
            let overwritten = output.overwrites.map(|r| registers[inputs.iter().position(|i| *i == r).unwrap()]);
            // The overwritten input is copied to the output first, so the others must survive that.
            let mut others = Pool::NONE;
            if let Some(overwritten) = overwritten {
                registers.iter().filter(|r| **r != overwritten).for_each(|r| others.add(Pool::one(*r)));
            }
            let variable = note.merge.unwrap_or(output.register);
            let register = match (self.homes[variable.index()], overwritten) {
                (Home::Register(register), _) => register,
                (_, Some(overwritten)) if self.free.contains(overwritten) => {
                    self.free.remove(Pool::one(overwritten));
                    overwritten
                }
                _ => self.take(class, others),
            };
            if let Some(overwritten) = overwritten
                && overwritten != register
            {
                self.insts.push(copy(overwritten, register, class));
            }
            results.push(register);
        }
        for (i, output) in outputs.iter().enumerate() {
            let register = results[i];
            if self.homes[output.register.index()] != Home::None {
                continue;
            }
            self.places[output.register.index()] = Place { register: Some(register), slot: None, next_use: note.outputs[i] };
            if note.outputs[i] == NEVER {
                self.release(register);
            } else if self.available.contains(register) {
                self.holders[register.index()] = Some(output.register);
            }
        }
        let inst = inst.with_registers(&registers, &results);
        if as_move(inst).is_none_or(|(from, to)| from != to) {
            self.insts.push(inst);
        }
    }
}

fn load(t: Physical, from: Slot, class: Class) -> Inst<Physical> {
    match class {
        Class::General => Inst::ldr_x_slot { from, t },
        Class::Vector => Inst::ldr_q_slot { from, t },
    }
}

fn store(t: Physical, to: Slot, class: Class) -> Inst<Physical> {
    match class {
        Class::General => Inst::str_x_slot { t, to },
        Class::Vector => Inst::str_q_slot { t, to },
    }
}

impl Function {
    pub fn allocate(&self, pool: Pool) -> Allocated {
        self.try_allocate(pool).expect("the stack frame isn't too large")
    }

    /// `None` if it needs too large a stack frame.
    pub fn try_allocate(&self, mut pool: Pool) -> Option<Allocated> {
        for number in self.code.blocks.iter().flat_map(|b| &b.insts).flat_map(|inst| inst.scratch()) {
            pool.remove(Pool::one(Physical::new(Class::Vector, number)));
        }
        let analysis = analyze(self);
        let (homes, variable_slots) = homes(self, &analysis, pool);

        let mut rewriter = Rewriter {
            function: self,
            homes: &homes,
            places: vec![Place::default(); self.registers.len()],
            available: Pool::NONE,
            free: Pool::NONE,
            holders: [None; 64],
            insts: vec![],
            slots: 0,
            frame: variable_slots,
            touched: Pool::NONE,
        };
        let mut blocks = vec![];
        let (mut inputs, mut outputs) = (vec![], vec![]);
        for (b, block) in self.code.blocks.iter().enumerate() {
            rewriter.available = pool;
            for (r, home) in homes.iter().enumerate() {
                if let Home::Register(register) = home {
                    rewriter.touched.add(Pool::one(*register));
                    if analysis.alive[r].contains(b) {
                        rewriter.available.remove(Pool::one(*register));
                    }
                }
            }
            rewriter.free = rewriter.available;
            rewriter.holders = [None; 64];
            rewriter.slots = variable_slots;
            for (inst, note) in block.insts.iter().zip(&analysis.notes[b]).filter(|(_, note)| !note.dead) {
                inst.inputs(&mut inputs);
                inst.outputs(&mut outputs);
                rewriter.inst(*inst, note, &inputs, &outputs);
            }
            let mut insts = std::mem::take(&mut rewriter.insts);
            if let Some(Inst::jump { to }) = insts.last()
                && self.code.position(*to) == b + 1
            {
                insts.pop();
            }
            blocks.push(Block { label: block.label, insts, is_rare: block.is_rare });
        }

        self.finish(blocks, &homes, &analysis, rewriter.frame, rewriter.touched)
    }

    /// Adds what has to happen when entering and leaving the function.
    fn finish(&self, mut blocks: Vec<Block<Physical>>, homes: &[Home], analysis: &Analysis, frame: u32, touched: Pool) -> Option<Allocated> {
        let class = |r: Physical| if GENERAL.contains(r) { Class::General } else { Class::Vector };
        let mut frame = frame;
        let saved: Vec<(Physical, Slot)> = touched.and(SAVED).iter().map(|r| (r, next_slot(&mut frame, class(r)))).collect();
        let frame = Slot(frame.next_multiple_of(2));
        if frame.0 >= MAX_SLOTS as u32 {
            return None;
        }
        let leave = |v: Physical| {
            let restore = saved.iter().map(|&(r, slot)| load(r, slot, class(r)));
            restore.chain((frame.0 > 0).then_some(Inst::leave { end: frame })).chain([Inst::ret { v }])
        };
        for block in &mut blocks {
            if block.insts.iter().any(|i| matches!(i, Inst::ret { .. })) {
                let insts = std::mem::take(&mut block.insts);
                for inst in insts {
                    match inst {
                        Inst::ret { v } => block.insts.extend(leave(v)),
                        _ => block.insts.push(inst),
                    }
                }
            }
        }

        let mut insts = vec![];
        if frame.0 > 0 {
            insts.push(Inst::enter { end: frame });
        }
        insts.extend(saved.iter().map(|&(r, slot)| store(r, slot, class(r))));
        let parameters: Vec<Physical> =
            (0..self.code.parameters.len()).map(|i| Physical::new(Class::General, i as u8)).collect();
        for (parameter, &register) in self.code.parameters.iter().zip(&parameters) {
            if let Home::Slot(slot) = homes[parameter.index()] {
                insts.push(store(register, slot, Class::General));
            }
        }
        for ((home, info), alive) in homes.iter().zip(&self.registers).zip(&analysis.alive) {
            // If only code that never runs needs it, something else can be in its register now.
            if let (Home::Register(t), Lifetime::Constant(from)) = (*home, info.lifetime)
                && alive.contains(0)
            {
                insts.push(match info.class {
                    Class::General => Inst::ldr_x_literal { from, t },
                    Class::Vector => Inst::ldr_q_literal { from, t },
                });
            }
        }

        // The new block goes first, and gets a label that nothing jumps to.
        let mut positions: Vec<usize> = self.code.positions.iter().map(|p| p + 1).collect();
        blocks.insert(0, Block { label: Label(positions.len() as u32), insts, is_rare: false });
        positions.push(0);
        Some(Allocated { code: Code { blocks, parameters, literals: self.code.literals.clone(), positions } })
    }
}
