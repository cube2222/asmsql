//! Functions, and how to build them.

use crate::{
    inst::Inst,
    operand::{
        B16, BitRange, Class, Cond, D2, H8, Index, Label, Literal, Mask, Number, Operand, P, Physical, Q, Register, S4, Slot, Type, Vector, Virtual, X,
    },
};
use std::{
    collections::HashMap,
    fmt,
    hash::{Hash, Hasher},
    marker::PhantomData,
};

/// Instructions that run from top to bottom, but may jump away at any point.
pub struct Block<R: Register> {
    pub label: Label,
    pub insts: Vec<Inst<R>>,
    /// See [`Builder::set_rare`].
    pub is_rare: bool,
}

/// A function's blocks, in the order they are laid out. Each one continues with the next.
pub struct Code<R: Register> {
    pub blocks: Vec<Block<R>>,
    pub parameters: Vec<R>,
    pub(crate) literals: Vec<u128>,
    /// Where the block of each label is in `blocks`.
    pub(crate) positions: Vec<usize>,
}

impl<R: Register> Code<R> {
    pub(crate) fn position(&self, label: Label) -> usize {
        self.positions[label.0 as usize]
    }
}

impl<R: Register> fmt::Display for Code<R> {
    /// Prints assembly that `clang` accepts, if the registers are physical.
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for block in &self.blocks {
            writeln!(f, "L{}:", block.label.0)?;
            for inst in &block.insts {
                inst.to_string().lines().try_for_each(|line| writeln!(f, "    {line}"))?;
            }
        }
        if !self.literals.is_empty() {
            writeln!(f, ".p2align 4")?;
        }
        for (i, literal) in self.literals.iter().enumerate() {
            writeln!(f, "C{i}: .quad {:#x}, {:#x}", *literal as u64, (literal >> 64) as u64)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Lifetime {
    /// Defined once, and only used in the block that defines it.
    Temporary,
    /// Can be set repeatedly, and used anywhere.
    Variable,
    /// Never changes, and can be used anywhere.
    Constant(Literal),
}

#[derive(Clone, Copy)]
pub(crate) struct Info {
    pub class: Class,
    pub lifetime: Lifetime,
}

pub struct Function {
    pub code: Code<Virtual>,
    /// By number of the virtual register.
    pub(crate) registers: Vec<Info>,
}

impl fmt::Display for Function {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.code.fmt(f)
    }
}

/// A value that never changes: a temporary, which only exists within its block, or a constant.
pub struct Val<T> {
    pub(crate) register: Virtual,
    ty: PhantomData<T>,
}

/// A variable. It keeps its value across blocks.
pub struct Var<T> {
    pub(crate) register: Virtual,
    ty: PhantomData<T>,
}

macro_rules! copy {
    ($($name:ident)*) => {$(
        impl<T> Clone for $name<T> {
            fn clone(&self) -> Self {
                *self
            }
        }
        impl<T> Copy for $name<T> {}
    )*};
}
copy!(Val Var);

impl<T> PartialEq for Val<T> {
    fn eq(&self, other: &Self) -> bool {
        self.register == other.register
    }
}

impl<T> Eq for Val<T> {}

impl<T> Hash for Val<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.register.hash(state);
    }
}

impl<T: Vector> Val<T> {
    /// The same bits as other lanes.
    pub fn cast<U: Vector>(self) -> Val<U> {
        Val { register: self.register, ty: PhantomData }
    }
}

impl<T: Type> Var<T> {
    /// The variable as a value, without copying it. It must not be set while the result is in use.
    pub fn fixed(self) -> Val<T> {
        Val { register: self.register, ty: PhantomData }
    }
}

/// What can be passed for an operand of type `O`.
pub trait Argument<O: Operand> {
    fn field(self) -> O::Field<Virtual>;
}

impl<T: Type + Operand<Field<Virtual> = Virtual>> Argument<T> for Val<T> {
    fn field(self) -> Virtual {
        self.register
    }
}

impl<T: Type + Operand<Field<Virtual> = Virtual>> Argument<T> for Var<T> {
    fn field(self) -> Virtual {
        self.register
    }
}

impl Argument<Index> for Val<X> {
    fn field(self) -> Virtual {
        self.register
    }
}

impl Argument<Index> for Var<X> {
    fn field(self) -> Virtual {
        self.register
    }
}

macro_rules! any_lanes {
    ($($ty:ty)*) => {$(
        impl Argument<Q> for Val<$ty> {
            fn field(self) -> Virtual {
                self.register
            }
        }
    )*};
}
any_lanes!(B16 H8 S4 D2);

impl<const MIN: u32, const MAX: u32, const STEP: u32> Argument<Number<MIN, MAX, STEP>> for usize {
    fn field(self) -> u32 {
        let fits = (MIN as usize..=MAX as usize).contains(&self) && self.is_multiple_of(STEP as usize);
        assert!(fits, "{self} is not a multiple of {STEP} from {MIN} to {MAX}");
        self as u32
    }
}

macro_rules! themselves {
    ($($ty:ty)*) => {$(
        impl Argument<$ty> for $ty {
            fn field(self) -> $ty {
                self
            }
        }
    )*};
}
themselves!(BitRange Mask Cond Label Literal Slot);

/// Builds a [`Function`] from top to bottom. The instructions are methods, defined in `inst.rs`.
#[derive(Default)]
pub struct Builder {
    blocks: Vec<Block<Virtual>>,
    positions: Vec<Option<usize>>,
    parameters: Vec<Virtual>,
    literals: Vec<u128>,
    /// Where each of these is, and the registers that have them. There can be thousands.
    known: HashMap<u128, Literal>,
    constants: HashMap<(Class, u128), Virtual>,
    pub(crate) registers: Vec<Info>,
    /// Which block each temporary belongs to.
    homes: Vec<usize>,
    is_rare: bool,
}

impl Builder {
    pub fn new() -> Self {
        let mut builder = Builder::default();
        let start = builder.label();
        builder.place(start);
        builder
    }

    fn register(&mut self, class: Class, lifetime: Lifetime) -> Virtual {
        self.registers.push(Info { class, lifetime });
        self.homes.push(self.blocks.len());
        Virtual(self.registers.len() as u32 - 1)
    }

    pub(crate) fn temporary<T: Type>(&mut self) -> Val<T> {
        Val { register: self.register(T::KIND.class(), Lifetime::Temporary), ty: PhantomData }
    }

    /// The next argument of the function. They all are 64-bit integers or pointers.
    pub fn parameter<T: Type>(&mut self) -> Var<T> {
        assert_eq!(T::KIND.class(), Class::General);
        assert!(self.parameters.len() < 8, "more parameters would be passed on the stack");
        let register = self.register(Class::General, Lifetime::Variable);
        self.parameters.push(register);
        Var { register, ty: PhantomData }
    }

    /// A variable that has to be set before it's used.
    pub fn uninitialized<T: Type>(&mut self) -> Var<T> {
        Var { register: self.register(T::KIND.class(), Lifetime::Variable), ty: PhantomData }
    }

    pub fn variable<T: Type>(&mut self, value: Val<T>) -> Var<T> {
        let variable = self.uninitialized();
        self.set(variable, value);
        variable
    }

    pub fn set<T: Type>(&mut self, variable: Var<T>, value: Val<T>) {
        let (n, d) = (value.register, variable.register);
        self.push(match T::KIND.class() {
            Class::General => Inst::mov_x { n, d },
            Class::Vector => Inst::mov_q { n, d },
        });
    }

    /// The variable's current value, which stays the same when the variable is set.
    pub fn get<T: Type>(&mut self, variable: Var<T>) -> Val<T> {
        let value = self.temporary();
        self.push(match T::KIND.class() {
            Class::General => Inst::mov_x { n: variable.register, d: value.register },
            Class::Vector => Inst::mov_q { n: variable.register, d: value.register },
        });
        value
    }

    /// Constants are loaded once, at the start of the function.
    pub fn constant<T: Type>(&mut self, value: T::Value) -> Val<T> {
        let (bits, class) = (T::pack(value), T::KIND.class());
        let register = self.constants.get(&(class, bits)).copied().unwrap_or_else(|| {
            let literal = *self.known.entry(bits).or_insert_with(|| {
                self.literals.push(bits);
                Literal(self.literals.len() as u32 - 1)
            });
            let register = self.register(class, Lifetime::Constant(literal));
            self.constants.insert((class, bits), register);
            register
        });
        Val { register, ty: PhantomData }
    }

    /// A label for a block that is placed later.
    pub fn label(&mut self) -> Label {
        self.positions.push(None);
        Label(self.positions.len() as u32 - 1)
    }

    /// Ends the current block, which continues with the one that starts here.
    pub fn place(&mut self, label: Label) {
        let position = self.positions[label.0 as usize].replace(self.blocks.len());
        assert!(position.is_none(), "a block can only be in one place");
        self.blocks.push(Block { label, insts: vec![], is_rare: self.is_rare });
    }

    /// Whether the next blocks aren't expected to run often. Then what they use is no reason to keep it in a register, even if they
    /// are a loop. Returns what it was before.
    pub fn set_rare(&mut self, is_rare: bool) -> bool {
        std::mem::replace(&mut self.is_rare, is_rare)
    }

    /// Starts a new block here, for jumping back to.
    pub fn place_here(&mut self) -> Label {
        let label = self.label();
        self.place(label);
        label
    }

    pub fn push(&mut self, inst: Inst<Virtual>) {
        let mut inputs = vec![];
        inst.inputs(&mut inputs);
        for input in inputs {
            let temporary = self.registers[input.index()].lifetime == Lifetime::Temporary;
            assert!(!temporary || self.homes[input.index()] == self.blocks.len(), "{input} in `{inst}` is from another block");
        }
        self.blocks.last_mut().unwrap().insts.push(inst);
    }

    pub fn finish(self) -> Function {
        let positions = self.positions.into_iter().map(|p| p.expect("all labels are placed")).collect();
        let code = Code { blocks: self.blocks, parameters: self.parameters, literals: self.literals, positions };
        Function { code, registers: self.registers }
    }
}

impl Builder {
    /// Adds any number of bytes to a pointer.
    pub fn add_bytes(&mut self, pointer: impl Argument<P>, bytes: usize) -> Val<P> {
        if bytes < 4096 {
            return self.add_p_imm(pointer, bytes);
        }
        let bytes = self.constant::<X>(bytes as u64);
        self.add_p(pointer, bytes)
    }
}

/// Bitwise instructions work on any lanes. These keep their type.
impl Builder {
    pub fn and<T: Vector>(&mut self, n: impl Argument<T>, m: impl Argument<T>) -> Val<T> {
        let (n, m): (Val<Q>, Val<Q>) = (any(n), any(m));
        self.and_q(n, m).cast()
    }

    pub fn orr<T: Vector>(&mut self, n: impl Argument<T>, m: impl Argument<T>) -> Val<T> {
        let (n, m): (Val<Q>, Val<Q>) = (any(n), any(m));
        self.orr_q(n, m).cast()
    }

    pub fn eor<T: Vector>(&mut self, n: impl Argument<T>, m: impl Argument<T>) -> Val<T> {
        let (n, m): (Val<Q>, Val<Q>) = (any(n), any(m));
        self.eor_q(n, m).cast()
    }

    /// `yes` where the mask is set, `no` elsewhere.
    pub fn select<T: Vector>(&mut self, mask: impl Argument<T>, yes: impl Argument<T>, no: impl Argument<T>) -> Val<T> {
        let (mask, yes, no): (Val<Q>, Val<Q>, Val<Q>) = (any(mask), any(yes), any(no));
        self.bsl_q(mask, yes, no).cast()
    }

    /// The same, for replacing some of the lanes of a variable.
    pub fn replace<T: Vector>(&mut self, no: impl Argument<T>, mask: impl Argument<T>, yes: impl Argument<T>) -> Val<T> {
        let (no, mask, yes): (Val<Q>, Val<Q>, Val<Q>) = (any(no), any(mask), any(yes));
        self.bit_q(no, yes, mask).cast()
    }
}

fn any<T: Operand<Field<Virtual> = Virtual>>(argument: impl Argument<T>) -> Val<Q> {
    Val { register: argument.field(), ty: PhantomData }
}

pub(crate) fn as_move<R: Register>(inst: Inst<R>) -> Option<(R, R)> {
    match inst {
        Inst::mov_x { n, d } | Inst::mov_q { n, d } => Some((n, d)),
        _ => None,
    }
}

/// A copy between registers of the same class.
pub(crate) fn copy(n: Physical, d: Physical, class: Class) -> Inst<Physical> {
    match class {
        Class::General => Inst::mov_x { n, d },
        Class::Vector => Inst::mov_q { n, d },
    }
}
