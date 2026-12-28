//! Runs random programs three ways, which must all agree: in the interpreter before and after
//! register allocation, and as machine code.

use super::Random;
use crate::{
    allocate::Pool,
    func::{Builder, Function, Val, Var},
    inst::Inst,
    jit::Kernel,
    operand::{B16, Class, Cond, Kind, Label, Literal, P, Q, Register, Sampler, Slot, Type, Virtual, X},
};

/// Room for the largest offset of a load, and some distance between the two pointers.
const MEMORY: usize = (65536 + 4096) / 16;
const DISTANCE: u64 = 1024;

struct Generator {
    random: Random,
    f: Builder,
    pointers: [Var<P>; 2],
    counters: Vec<Var<X>>,
    general: Vec<Var<X>>,
    vector: Vec<Var<Q>>,
    constants: Vec<Virtual>,
    /// Temporaries of the current block.
    temporaries: Vec<Virtual>,
    /// Labels after the current position.
    exits: Vec<Label>,
}

/// Operands for the next instruction. `made` are its outputs.
struct Operands<'a> {
    generator: &'a mut Generator,
    made: Vec<(Virtual, Kind)>,
}

impl Sampler<Virtual> for Operands<'_> {
    fn input(&mut self, kind: Kind) -> Virtual {
        let g = &mut *self.generator;
        match kind {
            Kind::Pointer => register(g.random.pick(&g.pointers)),
            Kind::Index => register(g.random.pick(&g.counters)),
            _ => g.value(kind.class()),
        }
    }
    fn output(&mut self, kind: Kind) -> Virtual {
        let r = match kind.class() {
            Class::General => self.generator.f.temporary::<X>().register,
            Class::Vector => self.generator.f.temporary::<Q>().register,
        };
        self.made.push((r, kind));
        r
    }
    fn below(&mut self, n: u32) -> u32 {
        self.generator.random.below(n as usize) as u32
    }
    fn label(&mut self) -> Option<Label> {
        let g = &mut *self.generator;
        g.random.chance(30).then(|| g.random.pick(&g.exits))
    }
    fn literal(&mut self) -> Option<Literal> {
        None
    }
    fn slot(&mut self) -> Option<Slot> {
        None
    }
}

fn register<T: Type>(variable: Var<T>) -> Virtual {
    variable.register
}

impl Generator {
    fn class(&self, r: Virtual) -> Class {
        self.f.registers[r.index()].class
    }

    fn value(&mut self, class: Class) -> Virtual {
        let temporaries: Vec<Virtual> = self.temporaries.iter().copied().filter(|r| self.class(*r) == class).collect();
        let constants: Vec<Virtual> = self.constants.iter().copied().filter(|r| self.class(*r) == class).collect();
        match self.random.below(10) {
            0..6 if !temporaries.is_empty() => self.random.pick(&temporaries),
            6 => self.random.pick(&constants),
            _ if class == Class::General => register(self.random.pick(&self.general)),
            _ => register(self.random.pick(&self.vector)),
        }
    }

    fn inst(&mut self) {
        if self.random.chance(15) {
            // Often sets the variable to the newest value, as in a running sum.
            let class = self.random.pick(&[Class::General, Class::Vector]);
            let newest = self.temporaries.last().copied().filter(|r| self.random.0 & 1 == 0 && self.class(*r) == class);
            let n = newest.unwrap_or_else(|| self.value(class));
            let inst = match class {
                Class::General => Inst::mov_x { n, d: register(self.random.pick(&self.general)) },
                Class::Vector => Inst::mov_q { n, d: register(self.random.pick(&self.vector)) },
            };
            return self.f.push(inst);
        }
        let number = self.random.below(Inst::<Virtual>::NAMES.len());
        let mut operands = Operands { generator: self, made: vec![] };
        let inst = Inst::sample(number, &mut operands);
        let made = operands.made;
        if let Some(inst) = inst.filter(|inst| !matches!(inst, Inst::ret { .. })) {
            self.f.push(inst);
            // What's loaded isn't a valid pointer, and what's calculated can't be compared.
            self.temporaries.extend(made.iter().filter(|(_, kind)| *kind != Kind::Pointer).map(|(r, _)| r));
        }
    }

    fn insts(&mut self, count: usize) {
        self.temporaries.clear();
        (0..count).for_each(|_| self.inst());
    }

    fn body(&mut self, size: usize, depth: usize) {
        for _ in 0..1 + self.random.below(3) {
            let count = self.random.below(size);
            self.insts(count);
            if depth < 2 && self.random.chance(50) {
                let zero = self.f.mov_x_imm(0);
                let counter = self.f.variable(zero);
                self.counters.push(counter);
                let start = self.f.place_here();
                let next = self.f.label();
                self.exits.push(next);
                self.body(size, depth + 1);
                self.exits.pop();
                self.f.place(next);
                let count = self.random.below(size);
                self.insts(count);
                let more = self.f.add_x_imm(counter, 1);
                self.f.set(counter, more);
                let rounds = 1 + self.random.below(3);
                self.f.branch_x_imm(counter, Cond::Lt, rounds, start);
                // It isn't set if something jumped past the loop.
                self.counters.pop();
            }
            self.f.place_here();
        }
    }
}

fn generate(seed: u64, size: usize) -> Function {
    let mut random = Random(seed);
    let mut f = Builder::new();
    let pointers = [f.parameter(), f.parameter()];
    let counters = vec![f.parameter()];
    f.clear_saturated();
    let mut general = vec![f.parameter()];
    let mut vector = vec![];
    let mut constants = vec![];
    for _ in 0..1 + random.below(3) {
        constants.push(f.constant::<X>(random.number()).register);
        constants.push(f.constant::<Q>(random.vector()).register);
    }
    for _ in 0..1 + random.below(size.min(40)) {
        let value: Val<X> = f.constant(random.number());
        general.push(f.variable(value));
    }
    for _ in 0..1 + random.below(size.min(40)) {
        let value: Val<Q> = f.constant(random.vector());
        vector.push(f.variable(value));
    }
    let end = f.label();
    let mut g =
        Generator { random, f, pointers, counters, general, vector, constants, temporaries: vec![], exits: vec![end] };
    g.body(size, 0);

    let Generator { mut f, pointers, general, vector, .. } = g;
    f.place(end);
    for (i, &v) in vector.iter().enumerate() {
        f.str_q(v, pointers[0], i * 16);
    }
    for (i, &v) in general.iter().enumerate() {
        f.str_x(v, pointers[0], vector.len() * 16 + i * 8);
    }
    f.ret(general[0]);
    f.finish()
}

fn check(seeds: std::ops::Range<u64>, pool: Pool, size: impl Fn(u64) -> usize) {
    let mut random = Random(seeds.start);
    let before: Vec<u128> = (0..MEMORY).map(|_| random.vector()).collect();
    let mut memory = before.clone();
    let start = memory.as_mut_ptr() as u64;
    let range = start as usize..start as usize + MEMORY * 16;
    let range = std::slice::from_ref(&range);

    for seed in seeds {
        let function = generate(seed, size(seed));
        let allocated = function.allocate(pool);
        let kernel = Kernel::new(&allocated);
        let code: extern "C" fn(u64, u64, u64, u64) -> u64 = unsafe { kernel.function() };

        let arguments = [start, start + DISTANCE, seed % 5, random.number()];
        let expected = unsafe { function.interpret(&arguments, range) };
        let changed = memory.clone();
        for how in ["after allocation", "as machine code"] {
            memory.copy_from_slice(&before);
            let result = match how {
                "after allocation" => unsafe { allocated.interpret(&arguments, range) },
                _ => code(arguments[0], arguments[1], arguments[2], arguments[3]),
            };
            let same = result == expected && memory == changed;
            assert!(same, "seed {seed}: different results {how}\n{function}\n---- allocated ----\n{allocated}");
        }
        memory.copy_from_slice(&before);
    }
}

#[test]
fn small() {
    check(0..1500, Pool::ALL, |seed| 1 + seed as usize / 100);
}

#[test]
fn large() {
    check(10_000..10_300, Pool::ALL, |_| 80);
}

#[test]
fn six_registers() {
    check(20_000..21_500, Pool::first(6), |seed| 1 + (seed as usize - 20_000) / 30);
}

#[test]
fn ten_registers() {
    check(30_000..30_500, Pool::first(10), |_| 30);
}

/// A variable that would be set next still has its old value if the instruction before that jumps away.
#[test]
fn jumping_away_before_setting_a_variable() {
    let mut f = Builder::new();
    let n: Var<X> = f.parameter();
    let five = f.constant::<X>(5);
    let result = f.variable(five);
    let end = f.label();
    let most = f.constant::<X>(i64::MAX as u64);
    let sum = f.add_x_checked(n, most, end);
    f.set(result, sum);
    f.place(end);
    f.ret(result);
    let kernel = Kernel::new(&f.finish().allocate(Pool::ALL));
    let run: extern "C" fn(i64) -> i64 = unsafe { kernel.function() };
    assert_eq!((run(1), run(-1)), (5, i64::MAX - 1));
}

/// Constants are loaded at the start. One that only unreachable code needs can share its register with one that's really used, so it must not be loaded after that.
#[test]
fn constants_for_unreachable_code() {
    const USED: u64 = 0x1234_5678_9abc_def0;
    const UNUSED: u64 = 0xfedc_ba98_7654_3210;
    let mut f = Builder::new();
    let n: Var<X> = f.parameter();
    let used = f.constant::<X>(USED);
    let used_vector = f.constant::<B16>([1; 16]);
    let (unused, unused_vector) = (f.constant::<X>(UNUSED), f.constant::<B16>([2; 16]));
    let end = f.label();
    let sum = f.add_x(n, used);
    let sum = f.variable(sum);
    let first = f.umov_x_high(used_vector.cast());
    let sum_of_both = f.add_x(sum, first);
    f.set(sum, sum_of_both);
    f.jump(end);
    f.place_here();
    let other = f.umov_x_high(unused_vector.cast());
    let other = f.add_x(other, unused);
    f.set(sum, other);
    f.place(end);
    f.ret(sum);
    let function = f.finish();
    let kernel = Kernel::new(&function.allocate(Pool::ALL));
    let run: extern "C" fn(u64) -> u64 = unsafe { kernel.function() };
    assert_eq!(run(5), 5 + USED + 0x0101_0101_0101_0101);
}

#[test]
fn constants_are_shared() {
    let mut f = Builder::new();
    let a = f.constant::<B16>([1; 16]);
    let b = f.constant::<B16>([1; 16]);
    assert_eq!(a.register, b.register);
}
