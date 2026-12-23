//! A slow interpreter, to test the encoder, the allocator and whatever generates the code.

use crate::{
    allocate::{Allocated, MAX_SLOTS},
    func::{Code, Function, Lifetime},
    operand::{Class, Label, Literal, Physical, Register, Slot},
};
use std::ops::Range;

enum Flow {
    Next,
    Jump(Label),
    Return(u64),
}

pub struct Cpu<'a> {
    /// `None` until they are set.
    registers: Vec<Option<u128>>,
    stack: Vec<Option<u128>>,
    literals: &'a [u128],
    memory: &'a [Range<usize>],
    saturated: bool,
    flow: Flow,
}

impl Cpu<'_> {
    pub(crate) fn register<R: Register>(&self, r: R) -> u128 {
        self.registers[r.index()].unwrap_or_else(|| panic!("{r:?} is read before it's set"))
    }

    pub(crate) fn set_register<R: Register>(&mut self, r: R, value: u128) {
        self.registers[r.index()] = Some(value);
    }

    pub(crate) fn stack(&self, slot: Slot) -> u128 {
        self.stack[slot.0 as usize].unwrap_or_else(|| panic!("{slot:?} is read before it's set"))
    }

    pub(crate) fn set_stack(&mut self, slot: Slot, value: u128) {
        self.stack[slot.0 as usize] = Some(value);
    }

    pub(crate) fn literal(&self, literal: Literal) -> u128 {
        self.literals[literal.0 as usize]
    }

    pub(crate) fn is_saturated(&self) -> bool {
        self.saturated
    }

    pub(crate) fn set_saturated(&mut self, value: bool) {
        self.saturated = value;
    }

    fn check<T>(&self, address: u64) -> *mut T {
        let range = address as usize..address as usize + size_of::<T>();
        let known = self.memory.iter().any(|m| m.start <= range.start && range.end <= m.end);
        assert!(known, "access to {range:x?}, outside of {:x?}", self.memory);
        address as *mut T
    }

    pub(crate) fn load<T: Copy>(&self, address: u64) -> T {
        unsafe { self.check::<T>(address).read_unaligned() }
    }

    pub(crate) fn store<T>(&self, address: u64, value: T) {
        unsafe { self.check::<T>(address).write_unaligned(value) }
    }

    pub(crate) fn jump(&mut self, to: Label) {
        self.flow = Flow::Jump(to);
    }

    pub(crate) fn ret(&mut self, value: u64) {
        self.flow = Flow::Return(value);
    }
}

fn run<R: Register>(code: &Code<R>, mut cpu: Cpu, arguments: &[u64]) -> (u64, Vec<Option<u128>>) {
    assert_eq!(code.parameters.len(), arguments.len());
    for (&parameter, &argument) in code.parameters.iter().zip(arguments) {
        cpu.set_register(parameter, argument as u128);
    }
    let (mut block, mut inst) = (0, 0);
    loop {
        let Some(&next) = code.blocks[block].insts.get(inst) else {
            (block, inst) = (block + 1, 0);
            continue;
        };
        inst += 1;
        cpu.flow = Flow::Next;
        next.run(&mut cpu);
        match cpu.flow {
            Flow::Next => {}
            Flow::Jump(to) => (block, inst) = (code.position(to), 0),
            Flow::Return(value) => return (value, cpu.registers),
        }
    }
}

impl Function {
    /// # Safety
    /// The function may access anything in `memory`, but panics if it tries anything else.
    pub unsafe fn interpret(&self, arguments: &[u64], memory: &[Range<usize>]) -> u64 {
        let literals = &self.code.literals;
        let constants = self.registers.iter().map(|r| match r.lifetime {
            Lifetime::Constant(literal) => Some(literals[literal.0 as usize]),
            _ => None,
        });
        let cpu = Cpu { registers: constants.collect(), stack: vec![], literals, memory, saturated: false, flow: Flow::Next };
        run(&self.code, cpu, arguments).0
    }
}

impl Allocated {
    /// Also checks that registers are restored where the calling convention asks for it.
    ///
    /// # Safety
    /// The function may access anything in `memory`, but panics if it tries anything else.
    pub unsafe fn interpret(&self, arguments: &[u64], memory: &[Range<usize>]) -> u64 {
        let before: Vec<_> = (0..64).map(|i| Some(0xbad << 64 | i)).collect();
        let cpu = Cpu { registers: before.clone(), stack: vec![None; MAX_SLOTS], literals: &self.code.literals, memory, saturated: false, flow: Flow::Next };
        let (result, after) = run(&self.code, cpu, arguments);
        let general = (18..31).map(|i| Physical::new(Class::General, i));
        for r in general.chain((8..16).map(|i| Physical::new(Class::Vector, i))) {
            let low = |registers: &[Option<u128>]| registers[r.index()].unwrap() as u64;
            assert_eq!(low(&before), low(&after), "{r:?} is not restored");
        }
        result
    }
}
