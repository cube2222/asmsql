//! What instructions operate on: registers of different types, and numbers that are part of the
//! instruction itself.

use crate::{encode::Layout, interpret::Cpu};
use std::fmt::{self, Debug, Display};

/// The two register files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    General,
    Vector,
}

/// What an instruction refers to: [`Virtual`] registers before allocation, [`Physical`] ones after.
pub trait Register: Copy + Eq + Debug + Display {
    fn index(self) -> usize;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Virtual(pub(crate) u32);

impl Register for Virtual {
    fn index(self) -> usize {
        self.0 as usize
    }
}

impl Display for Virtual {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

/// General purpose registers are numbered from 0, and vector registers from 32. Number 31 would be
/// the stack pointer or zero, depending on the instruction. It's never used here: instructions
/// that need one of the two have it built in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Physical(u8);

impl Physical {
    pub fn new(class: Class, number: u8) -> Self {
        debug_assert!(number < if class == Class::General { 31 } else { 32 });
        Physical(number + if class == Class::General { 0 } else { 32 })
    }

    pub fn number(self) -> u8 {
        self.0 % 32
    }
}

impl Register for Physical {
    fn index(self) -> usize {
        self.0 as usize
    }
}

impl Display for Physical {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.number())
    }
}

/// How a value may be used. Random programs need this to only follow valid pointers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    General,
    Pointer,
    /// A number of elements, added to a pointer.
    Index,
    Vector,
}

impl Kind {
    pub fn class(self) -> Class {
        if self == Kind::Vector { Class::Vector } else { Class::General }
    }
}

/// The type of a value in a register. They only exist in Rust's type system, so that operator code
/// can't mix them up, and in the interpreter.
pub trait Type: Copy + 'static {
    const KIND: Kind;
    type Value: Copy;
    fn unpack(bits: u128) -> Self::Value;
    fn pack(value: Self::Value) -> u128;
}

/// Types in vector registers. Casting between them is free.
pub trait Vector: Type + Operand<Field<Virtual> = Virtual> {}

/// One operand in the instruction table.
pub trait Operand {
    /// How an instruction stores it. Only registers depend on `R`.
    type Field<R: Register>: Copy + Debug;
    type Value;

    /// The number to put into the instruction word. Not shifted into place yet.
    fn bits(field: Self::Field<Physical>, at: &Layout) -> u32;
    fn show<R: Register>(field: Self::Field<R>) -> impl Display;
    fn value<R: Register>(field: Self::Field<R>, cpu: &Cpu) -> Self::Value;
    /// Swaps the register, if this is one.
    fn replace<R: Register, S: Register>(field: Self::Field<R>, with: impl FnMut() -> S) -> Self::Field<S>;
    fn register<R: Register>(_: Self::Field<R>) -> Option<R> {
        None
    }
    fn label<R: Register>(_: Self::Field<R>) -> Option<Label> {
        None
    }
    fn sample<R: Register>(from: &mut impl Sampler<R>) -> Option<Self::Field<R>>;
}

/// Supplies the operands of random instructions, for tests. `None` means that it can't provide one.
pub trait Sampler<R> {
    fn input(&mut self, kind: Kind) -> R;
    fn output(&mut self, kind: Kind) -> R;
    /// A random number below `n`.
    fn below(&mut self, n: u32) -> u32;
    fn label(&mut self) -> Option<Label>;
    fn literal(&mut self) -> Option<Literal>;
    fn slot(&mut self) -> Option<Slot>;
}

// ---- Registers ----

macro_rules! types {
    ($($(#[$doc:meta])* $name:ident: $kind:ident, $value:ty, $unpack:expr, $pack:expr;)*) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug)]
        pub enum $name {}

        impl Type for $name {
            const KIND: Kind = Kind::$kind;
            type Value = $value;
            fn unpack(bits: u128) -> $value {
                $unpack(bits)
            }
            fn pack(value: $value) -> u128 {
                $pack(value)
            }
        }

        impl Operand for $name {
            type Field<R: Register> = R;
            type Value = $value;
            fn bits(field: Physical, _: &Layout) -> u32 {
                field.number() as u32
            }
            fn show<R: Register>(field: R) -> impl Display {
                field
            }
            fn value<R: Register>(field: R, cpu: &Cpu) -> $value {
                Self::unpack(cpu.register(field))
            }
            fn replace<R: Register, S: Register>(_: R, mut with: impl FnMut() -> S) -> S {
                with()
            }
            fn register<R: Register>(field: R) -> Option<R> {
                Some(field)
            }
            fn sample<R: Register>(from: &mut impl Sampler<R>) -> Option<R> {
                Some(from.input(Self::KIND))
            }
        }
    )*};
}

macro_rules! lanes {
    ($int:ty, $n:literal) => {
        [$int; $n]
    };
}

fn split<const N: usize, const BYTES: usize>(bits: u128) -> [[u8; BYTES]; N] {
    let bytes = bits.to_le_bytes();
    std::array::from_fn(|i| std::array::from_fn(|b| bytes[i * BYTES + b]))
}

fn join<const N: usize, const BYTES: usize>(lanes: [[u8; BYTES]; N]) -> u128 {
    let mut bytes = [0; 16];
    lanes.iter().zip(bytes.chunks_exact_mut(BYTES)).for_each(|(lane, out)| out.copy_from_slice(lane));
    u128::from_le_bytes(bytes)
}

types! {
    /// A 64-bit number in a general purpose register.
    X: General, u64, |b| b as u64, |v| v as u128;
    /// A pointer.
    P: Pointer, u64, |b| b as u64, |v| v as u128;
    /// A number of elements, added to a pointer. Takes an [`X`].
    Index: Index, u64, |b| b as u64, |v| v as u128;
    /// 16 lanes of 8 bits.
    B16: Vector, lanes!(u8, 16), u128::to_le_bytes, u128::from_le_bytes;
    /// 8 lanes of 16 bits.
    H8: Vector, lanes!(u16, 8), |b| split::<8, 2>(b).map(u16::from_le_bytes), |v: [u16; 8]| join(v.map(u16::to_le_bytes));
    /// 4 lanes of 32 bits.
    S4: Vector, lanes!(u32, 4), |b| split::<4, 4>(b).map(u32::from_le_bytes), |v: [u32; 4]| join(v.map(u32::to_le_bytes));
    /// 2 lanes of 64 bits.
    D2: Vector, lanes!(u64, 2), |b| split::<2, 8>(b).map(u64::from_le_bytes), |v: [u64; 2]| join(v.map(u64::to_le_bytes));
    /// A single 64-bit number in a vector register.
    D: Vector, u64, |b| b as u64, |v| v as u128;
    /// All 128 bits, for instructions that don't care about lanes.
    Q: Vector, u128, |b| b, |v| v;
}

impl Vector for B16 {}
impl Vector for H8 {}
impl Vector for S4 {}
impl Vector for D2 {}
impl Vector for D {}
impl Vector for Q {}

// ---- Numbers ----

/// A number from `MIN` to `MAX`, stored in units of `STEP`.
#[derive(Clone, Copy, Debug)]
pub enum Number<const MIN: u32, const MAX: u32, const STEP: u32> {}

pub type U12 = Number<0, 4095, 1>;
pub type U16 = Number<0, 65535, 1>;
/// A byte offset from a pointer, for elements of `SIZE` bytes. `MAX` is 4095 of them.
pub type Offset1 = Number<0, 4095, 1>;
pub type Offset2 = Number<0, 8190, 2>;
pub type Offset4 = Number<0, 16380, 4>;
pub type Offset8 = Number<0, 32760, 8>;
pub type Offset16 = Number<0, 65520, 16>;
/// The offset of a pair of elements.
pub type PairOffset16 = Number<0, 1008, 16>;
pub type PairOffset8 = Number<0, 504, 8>;
pub type PairOffset4 = Number<0, 252, 4>;
/// An offset that doesn't have to be a multiple of the size.
pub type AnyOffset = Number<0, 255, 1>;
/// Shifts by a constant. Left shifts start at 0 and right shifts at 1, except for `X`.
pub type Shift64 = Number<0, 63, 1>;
pub type Left32 = Number<0, 31, 1>;
pub type Left64 = Number<0, 63, 1>;
pub type Right8 = Number<1, 8, 1>;
pub type Right16 = Number<1, 16, 1>;
pub type Right32 = Number<1, 32, 1>;
pub type Right64 = Number<1, 64, 1>;
pub type Lane<const MAX: u32> = Number<0, MAX, 1>;

impl<const MIN: u32, const MAX: u32, const STEP: u32> Operand for Number<MIN, MAX, STEP> {
    type Field<R: Register> = u32;
    type Value = u64;
    fn bits(field: u32, _: &Layout) -> u32 {
        field / STEP
    }
    fn show<R: Register>(field: u32) -> impl Display {
        field
    }
    fn value<R: Register>(field: u32, _: &Cpu) -> u64 {
        field as u64
    }
    fn replace<R: Register, S: Register>(field: u32, _: impl FnMut() -> S) -> u32 {
        field
    }
    fn sample<R: Register>(from: &mut impl Sampler<R>) -> Option<u32> {
        Some(MIN + from.below((MAX - MIN) / STEP + 1) * STEP)
    }
}

/// Some neighboring bits of a 64-bit number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitRange {
    pub start: u32,
    pub len: u32,
}

impl BitRange {
    pub fn of(self, value: u64) -> u64 {
        value << (64 - self.start - self.len) >> (64 - self.len)
    }

    fn mask(self) -> u64 {
        u64::MAX >> (64 - self.len) << self.start
    }
}

impl Operand for BitRange {
    type Field<R: Register> = BitRange;
    type Value = BitRange;
    fn bits(field: BitRange, _: &Layout) -> u32 {
        field.start << 16 | (field.start + field.len - 1) << 10
    }
    fn show<R: Register>(field: BitRange) -> impl Display {
        format!("#{}, #{}", field.start, field.len)
    }
    fn value<R: Register>(field: BitRange, _: &Cpu) -> BitRange {
        field
    }
    fn replace<R: Register, S: Register>(field: BitRange, _: impl FnMut() -> S) -> BitRange {
        field
    }
    fn sample<R: Register>(from: &mut impl Sampler<R>) -> Option<BitRange> {
        let start = from.below(64);
        Some(BitRange { start, len: 1 + from.below(64 - start) })
    }
}

/// The same bits, as a mask for the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mask(pub BitRange);

impl Operand for Mask {
    type Field<R: Register> = Mask;
    type Value = u64;
    fn bits(Mask(field): Mask, _: &Layout) -> u32 {
        ((64 - field.start) % 64) << 16 | (field.len - 1) << 10
    }
    fn show<R: Register>(field: Mask) -> impl Display {
        format!("{:#x}", field.0.mask())
    }
    fn value<R: Register>(Mask(field): Mask, _: &Cpu) -> u64 {
        field.mask()
    }
    fn replace<R: Register, S: Register>(field: Mask, _: impl FnMut() -> S) -> Mask {
        field
    }
    fn sample<R: Register>(from: &mut impl Sampler<R>) -> Option<Mask> {
        let start = from.below(64);
        // All 64 bits can't be encoded.
        Some(Mask(BitRange { start, len: 1 + from.below((64 - start).min(63)) }))
    }
}

/// How two numbers compare. The last four are for unsigned ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cond {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Below,
    BelowEq,
    Above,
    AboveEq,
}

impl Cond {
    pub const ALL: [Cond; 10] = {
        use Cond::*;
        [Eq, Ne, Lt, Le, Gt, Ge, Below, BelowEq, Above, AboveEq]
    };

    pub fn holds(self, a: u64, b: u64) -> bool {
        let (signed_a, signed_b) = (a as i64, b as i64);
        match self {
            Cond::Eq => a == b,
            Cond::Ne => a != b,
            Cond::Lt => signed_a < signed_b,
            Cond::Le => signed_a <= signed_b,
            Cond::Gt => signed_a > signed_b,
            Cond::Ge => signed_a >= signed_b,
            Cond::Below => a < b,
            Cond::BelowEq => a <= b,
            Cond::Above => a > b,
            Cond::AboveEq => a >= b,
        }
    }
}

impl Operand for Cond {
    type Field<R: Register> = Cond;
    type Value = Cond;
    fn bits(field: Cond, _: &Layout) -> u32 {
        match field {
            Cond::Eq => 0,
            Cond::Ne => 1,
            Cond::AboveEq => 2,
            Cond::Below => 3,
            Cond::Above => 8,
            Cond::BelowEq => 9,
            Cond::Ge => 10,
            Cond::Lt => 11,
            Cond::Gt => 12,
            Cond::Le => 13,
        }
    }
    fn show<R: Register>(field: Cond) -> impl Display {
        match field {
            Cond::Eq => "eq",
            Cond::Ne => "ne",
            Cond::AboveEq => "hs",
            Cond::Below => "lo",
            Cond::Above => "hi",
            Cond::BelowEq => "ls",
            Cond::Ge => "ge",
            Cond::Lt => "lt",
            Cond::Gt => "gt",
            Cond::Le => "le",
        }
    }
    fn value<R: Register>(field: Cond, _: &Cpu) -> Cond {
        field
    }
    fn replace<R: Register, S: Register>(field: Cond, _: impl FnMut() -> S) -> Cond {
        field
    }
    fn sample<R: Register>(from: &mut impl Sampler<R>) -> Option<Cond> {
        Some(Cond::ALL[from.below(10) as usize])
    }
}

// ---- Places in the function ----

macro_rules! places {
    ($($(#[$doc:meta])* $name:ident, $text:literal, $scale:literal, $bits:ident, $sample:ident;)*) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct $name(pub(crate) u32);

        impl Operand for $name {
            type Field<R: Register> = $name;
            type Value = $name;
            fn bits(field: $name, at: &Layout) -> u32 {
                at.$bits(field)
            }
            fn show<R: Register>(field: $name) -> impl Display {
                format!($text, field.0 * $scale)
            }
            fn value<R: Register>(field: $name, _: &Cpu) -> $name {
                field
            }
            fn replace<R: Register, S: Register>(field: $name, _: impl FnMut() -> S) -> $name {
                field
            }
            fn label<R: Register>(field: $name) -> Option<Label> {
                places!(@label $name, field)
            }
            fn sample<R: Register>(from: &mut impl Sampler<R>) -> Option<$name> {
                from.$sample()
            }
        }
    )*};
    (@label Label, $field:ident) => { Some($field) };
    (@label $other:ident, $field:ident) => { { let _ = $field; None } };
}

places! {
    /// A block to jump to. Its bits are the distance in instructions.
    Label, "L{}", 1, to_label, label;
    /// A constant stored after the code. Its bits are the distance in instructions.
    Literal, "C{}", 1, to_literal, literal;
    /// 8 bytes of the stack frame. Its bits are its number. A vector takes two of them, and the first one has an even number.
    Slot, "{}", 8, slot, slot;
}
