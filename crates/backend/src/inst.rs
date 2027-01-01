//! The instruction table. Each instruction is defined exactly once, and everything else that has to
//! know about it is generated from here: the [`Builder`] method, the encoding, the operands for
//! the register allocator, the text form, and what it does in the interpreter.
//!
//! An entry can stand for several machine instructions. That's how flags are kept out of the IR:
//! whatever sets them is in the same entry as what reads them.

use crate::{
    encode::Layout,
    floats,
    func::{Argument, Builder, Val},
    interpret::Cpu,
    operand::*,
    rare::RareLanes,
};
use std::{array::from_fn, fmt};

/// The most registers any instruction reads, and writes.
pub const MAX_INPUTS: usize = 5;
pub const MAX_OUTPUTS: usize = 2;

#[derive(Clone, Copy, Debug)]
pub struct Output<R> {
    pub register: R,
    /// The input that the instruction overwrites with this output.
    pub overwrites: Option<R>,
}

impl<R: Register> Inst<R> {
    /// Vector registers that the instruction changes apart from its outputs. The allocator doesn't use
    /// them in functions with such an instruction.
    pub fn scratch(self) -> std::ops::Range<u8> {
        if let Inst::tbl_64b { .. } | Inst::tbl_32b_twice { .. } | Inst::float_bits { .. } | Inst::remainder_2d { .. } | Inst::rare_2d { .. } = self { SCRATCH } else { 0..0 }
    }

    /// Whether the code after this only runs if something jumps to it.
    pub fn is_end(self) -> bool {
        matches!(self, Inst::jump { .. } | Inst::ret { .. })
    }

    /// Whether it can set the CPU's flag for numbers that were cut off. It's there even if nothing
    /// uses the result.
    pub fn saturates(self) -> bool {
        use Inst::*;
        matches!(self, sqadd_4s { .. } | sqadd_2d { .. } | sqsub_4s { .. } | sqsub_2d { .. } | uqadd_2d { .. } | sqxtn_2s { .. } | sqxtn2_4s { .. })
    }
}

pub const SCRATCH: std::ops::Range<u8> = 28..32;

/// ```text
/// name(inputs) -> (outputs) "text" [machine code] { what it does }
/// ```
///
/// `d: X = a` means that the instruction overwrites its input `a` with `d`.
macro_rules! instructions {
    ($cpu:ident; $(
        $(#[$doc:meta])*
        $name:ident($($in:ident: $in_ty:ty),*) -> ($($out:ident: $out_ty:ty $(= $tied:ident)?),*)
            $text:literal [$($word:expr),+] $run:block
    )*) => {
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug)]
        pub enum Inst<R: Register> {
            $($name { $($in: <$in_ty as Operand>::Field<R>,)* $($out: <$out_ty as Operand>::Field<R>,)* },)*
        }

        #[allow(unused_variables, unused_parens, unused_mut, clippy::unused_unit, clippy::double_parens)]
        impl<R: Register> Inst<R> {
            pub const NAMES: &[&str] = &[$(stringify!($name)),*];

            pub fn inputs(self, into: &mut Vec<R>) {
                into.clear();
                match self {
                    $(Inst::$name { $($in,)* $($out,)* } => { $(into.extend(<$in_ty as Operand>::register::<R>($in));)* })*
                }
            }

            pub fn outputs(self, into: &mut Vec<Output<R>>) {
                into.clear();
                match self {
                    $(Inst::$name { $($in,)* $($out,)* } => {
                        $(into.push(Output { register: $out, overwrites: None $(.or(Some($tied)))? });)*
                    })*
                }
            }

            /// The block this may jump to.
            pub fn target(self) -> Option<Label> {
                match self {
                    $(Inst::$name { $($in,)* $($out,)* } => None$(.or(<$in_ty as Operand>::label::<R>($in)))*,)*
                }
            }

            /// The same instruction with other registers, in the order of `inputs` and `outputs`.
            pub fn with_registers<S: Register>(self, inputs: &[S], outputs: &[S]) -> Inst<S> {
                let (mut inputs, mut outputs) = (inputs.iter(), outputs.iter());
                match self {
                    $(Inst::$name { $($in,)* $($out,)* } => Inst::$name {
                        $($in: <$in_ty as Operand>::replace::<R, S>($in, || *inputs.next().unwrap()),)*
                        $($out: *outputs.next().unwrap(),)*
                    },)*
                }
            }

            pub(crate) fn run(self, $cpu: &mut Cpu) {
                match self {
                    $(Inst::$name { $($in,)* $($out,)* } => {
                        let registers: &[R] = &[$($out),*];
                        $(let $in = <$in_ty as Operand>::value::<R>($in, $cpu);)*
                        let ($($out),*) = $run;
                        let mut registers = registers.iter();
                        $($cpu.set_register(*registers.next().unwrap(), <$out_ty as Type>::pack($out));)*
                    })*
                }
            }

            /// Makes a random instruction of the given number in `NAMES`.
            pub fn sample<S: Sampler<R>>(number: usize, from: &mut S) -> Option<Self> {
                let options = [$(|from: &mut S| Some({
                    $(let $in = <$in_ty as Operand>::sample::<R>(from)?;)*
                    $(let $out = from.output(<$out_ty as Type>::KIND);)*
                    Inst::$name { $($in,)* $($out,)* }
                })),*];
                options[number](from)
            }
        }

        #[allow(unused_variables)]
        impl<R: Register> fmt::Display for Inst<R> {
            fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
                match *self {
                    $(Inst::$name { $($in,)* $($out,)* } => {
                        $(let $in = <$in_ty as Operand>::show::<R>($in);)*
                        $(let $out = <$out_ty as Operand>::show::<R>($out);)*
                        write!(f, $text)
                    })*
                }
            }
        }

        #[allow(unused_variables)]
        impl Inst<Physical> {
            pub(crate) const fn words(&self) -> u32 {
                match self {
                    $(Inst::$name { .. } => [$(stringify!($word)),+].len() as u32,)*
                }
            }

            pub(crate) fn encode(self, at: &Layout, into: &mut Vec<u32>) {
                match self {
                    $(Inst::$name { $($in,)* $($out,)* } => {
                        $(let $in = <$in_ty as Operand>::bits($in, at);)*
                        $(let $out = <$out_ty as Operand>::bits($out, at);)*
                        into.extend([$($word),+]);
                    })*
                }
            }
        }

        #[allow(unused_parens, clippy::unused_unit, clippy::double_parens, clippy::let_unit_value)]
        impl Builder {
            $(
                $(#[$doc])*
                #[doc = concat!("```text\n", $text, "\n```")]
                pub fn $name(&mut self, $($in: impl Argument<$in_ty>),*) -> ($(Val<$out_ty>),*) {
                    let ($($out),*) = ($(self.temporary::<$out_ty>()),*);
                    self.push(Inst::$name { $($in: $in.field(),)* $($out: $out.register,)* });
                    ($($out),*)
                }
            )*
        }
    };
}

/// A distance in 19 bits, as in conditional branches.
fn near(distance: u32) -> u32 {
    (distance & 0x7ffff) << 5
}

fn mask32(set: bool) -> u32 {
    if set { u32::MAX } else { 0 }
}

fn mask64(set: bool) -> u64 {
    if set { u64::MAX } else { 0 }
}

fn shift32(value: u32, by: u32) -> u32 {
    match by as i8 {
        by @ 0..32 => value << by,
        by @ -31..0 => value >> -by,
        _ => 0,
    }
}

fn shift64(value: u64, by: u64) -> u64 {
    match by as i8 {
        by @ 0..64 => value << by,
        by @ -63..0 => value >> -by,
        _ => 0,
    }
}

/// The same for numbers with a sign, which stays when they are shifted to the right.
fn shift32_signed(value: u32, by: u32) -> u32 {
    match by as i8 {
        by @ ..0 => (value as i32 >> by.unsigned_abs().min(31)) as u32,
        _ => shift32(value, by),
    }
}

fn shift64_signed(value: u64, by: u64) -> u64 {
    match by as i8 {
        by @ ..0 => (value as i64 >> by.unsigned_abs().min(63)) as u64,
        _ => shift64(value, by),
    }
}

/// The closest number that fits, and whether that's a different one.
fn saturate<const N: usize, T: Copy + TryFrom<i128>>(cpu: &mut Cpu, lanes: [i128; N], min: T, max: T) -> [T; N] {
    lanes.map(|lane| {
        lane.try_into().unwrap_or_else(|_| {
            cpu.set_saturated(true);
            if lane < 0 { min } else { max }
        })
    })
}

fn saturate32<const N: usize>(cpu: &mut Cpu, lanes: [i128; N]) -> [u32; N] {
    saturate(cpu, lanes, i32::MIN, i32::MAX).map(|lane| lane as u32)
}

fn saturate64(cpu: &mut Cpu, lanes: [i128; 2]) -> [u64; 2] {
    saturate(cpu, lanes, i64::MIN, i64::MAX).map(|lane| lane as u64)
}

fn wide(lane: u64) -> i128 {
    lane as i64 as i128
}

fn float(bits: u64) -> f64 {
    f64::from_bits(bits)
}

/// What a round of AES replaces each byte with.
static AES_BYTES: [u8; 256] = {
    let (mut table, mut byte) = ([0; 256], 0);
    while byte < 256 {
        // The 254th power is the inverse.
        let (mut inverse, mut i) = (1, 0);
        while i < 254 {
            inverse = aes_product(inverse, byte as u8);
            i += 1;
        }
        let (mut result, mut by) = (0x63, 0);
        while by < 5 {
            result ^= inverse.rotate_left(by);
            by += 1;
        }
        table[byte] = result;
        byte += 1;
    }
    table
};

/// In the field that AES uses.
const fn aes_product(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b > 0 {
        if b & 1 == 1 {
            product ^= a;
        }
        a = a << 1 ^ if a >> 7 == 1 { 0x1b } else { 0 };
        b >>= 1;
    }
    product
}

/// What [`Builder::aes_16b`] does.
pub fn aes_round(a: [u8; 16], m: [u8; 16]) -> [u8; 16] {
    // Four columns with four bytes each. The rows are rotated by different distances.
    let bytes: [u8; 16] = from_fn(|i| {
        let from = (i + 4 * (i % 4)) % 16;
        AES_BYTES[(a[from] ^ m[from]) as usize]
    });
    let double = |byte: u8| byte << 1 ^ (byte >> 7) * 0x1b;
    from_fn(|i| {
        let column = |row: usize| bytes[i / 4 * 4 + (i + row) % 4];
        double(column(0) ^ column(1)) ^ column(1) ^ column(2) ^ column(3)
    })
}

fn sha256_mixed(word: u32, turns: [u32; 2], shift: u32) -> u32 {
    word.rotate_right(turns[0]) ^ word.rotate_right(turns[1]) ^ word >> shift
}

/// Four rounds of SHA-256, as in [FIPS 180-4](https://nvlpubs.nist.gov/nistpubs/FIPS/NIST.FIPS.180-4.pdf).
fn sha256_rounds(abcd: [u32; 4], efgh: [u32; 4], words: [u32; 4]) -> ([u32; 4], [u32; 4]) {
    let turned = |word: u32, turns: [u32; 3]| turns.into_iter().fold(0, |all, by| all ^ word.rotate_right(by));
    let ([mut a, mut b, mut c, mut d], [mut e, mut f, mut g, mut h]) = (abcd, efgh);
    for word in words {
        let first = h.wrapping_add(turned(e, [6, 11, 25])).wrapping_add(e & f ^ !e & g).wrapping_add(word);
        let second = turned(a, [2, 13, 22]).wrapping_add(a & b ^ a & c ^ b & c);
        (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(first), c, b, a, first.wrapping_add(second));
    }
    ([a, b, c, d], [e, f, g, h])
}

fn turned(word: u64, turns: [u32; 3]) -> u64 {
    turns.into_iter().fold(0, |all, by| all ^ word.rotate_right(by))
}

fn sha512_mixed(word: u64, turns: [u32; 2], shift: u32) -> u64 {
    word.rotate_right(turns[0]) ^ word.rotate_right(turns[1]) ^ word >> shift
}

/// Calculates with the lanes of two vectors with 64-bit floats.
fn floats64(n: [u64; 2], m: [u64; 2], calculate: impl Fn(f64, f64) -> f64) -> [u64; 2] {
    from_fn(|i| floats::or_nan64(calculate(float(n[i]), float(m[i])), &[n[i], m[i]]))
}

/// The same for 32 bits.
fn floats32(n: [u32; 4], m: [u32; 4], calculate: impl Fn(f32, f32) -> f32) -> [u32; 4] {
    from_fn(|i| floats::or_nan32(calculate(f32::from_bits(n[i]), f32::from_bits(m[i])), &[n[i], m[i]]))
}

instructions! { cpu;
    // ---- General purpose registers ----

    mov_x(n: X) -> (d: X) "mov x{d}, x{n}" [0xaa0003e0 | n << 16 | d] { n }
    mov_x_imm(imm: U16) -> (d: X) "mov x{d}, #{imm}" [0xd2800000 | imm << 5 | d] { imm }
    add_x(n: X, m: X) -> (d: X) "add x{d}, x{n}, x{m}" [0x8b000000 | m << 16 | n << 5 | d] { n.wrapping_add(m) }
    /// `n + (m << by)`
    add_x_lsl(n: X, m: X, by: Shift64) -> (d: X)
        "add x{d}, x{n}, x{m}, lsl #{by}" [0x8b000000 | m << 16 | by << 10 | n << 5 | d] { n.wrapping_add(m << by) }
    /// `n + (m >> by)`
    add_x_lsr(n: X, m: X, by: Shift64) -> (d: X)
        "add x{d}, x{n}, x{m}, lsr #{by}" [0x8b400000 | m << 16 | by << 10 | n << 5 | d] { n.wrapping_add(m >> by) }
    /// Only adds the lowest byte of `m`.
    add_x_byte(n: X, m: X) -> (d: X) "add x{d}, x{n}, w{m}, uxtb" [0x8b200000 | m << 16 | n << 5 | d] { n.wrapping_add(m & 0xff) }
    add_x_imm(n: X, imm: U12) -> (d: X) "add x{d}, x{n}, #{imm}" [0x91000000 | imm << 10 | n << 5 | d] { n.wrapping_add(imm) }
    sub_x(n: X, m: X) -> (d: X) "sub x{d}, x{n}, x{m}" [0xcb000000 | m << 16 | n << 5 | d] { n.wrapping_sub(m) }
    sub_x_imm(n: X, imm: U12) -> (d: X) "sub x{d}, x{n}, #{imm}" [0xd1000000 | imm << 10 | n << 5 | d] { n.wrapping_sub(imm) }
    mul_x(n: X, m: X) -> (d: X) "mul x{d}, x{n}, x{m}" [0x9b007c00 | m << 16 | n << 5 | d] { n.wrapping_mul(m) }
    /// `a + n * m`
    madd_x(n: X, m: X, a: X) -> (d: X)
        "madd x{d}, x{n}, x{m}, x{a}" [0x9b000000 | m << 16 | a << 10 | n << 5 | d] { a.wrapping_add(n.wrapping_mul(m)) }
    /// The high 64 bits of the signed product.
    smulh_x(n: X, m: X) -> (d: X)
        "smulh x{d}, x{n}, x{m}" [0x9b407c00 | m << 16 | n << 5 | d] { ((n as i64 as i128 * m as i64 as i128) >> 64) as u64 }
    /// The high 64 bits of the unsigned product.
    umulh_x(n: X, m: X) -> (d: X)
        "umulh x{d}, x{n}, x{m}" [0x9bc07c00 | m << 16 | n << 5 | d] { ((n as u128 * m as u128) >> 64) as u64 }
    /// Without the digits after the point. 0 if `m` is 0, and it wraps around for the smallest number divided by -1.
    sdiv_x(n: X, m: X) -> (d: X)
        "sdiv x{d}, x{n}, x{m}" [0x9ac00c00 | m << 16 | n << 5 | d] { if m == 0 { 0 } else { (n as i64).wrapping_div(m as i64) as u64 } }
    /// `a - n * m`
    msub_x(n: X, m: X, a: X) -> (d: X)
        "msub x{d}, x{n}, x{m}, x{a}" [0x9b008000 | m << 16 | a << 10 | n << 5 | d] { a.wrapping_sub(n.wrapping_mul(m)) }
    and_x(n: X, m: X) -> (d: X) "and x{d}, x{n}, x{m}" [0x8a000000 | m << 16 | n << 5 | d] { n & m }
    and_x_imm(n: X, mask: Mask) -> (d: X) "and x{d}, x{n}, #{mask}" [0x92400000 | mask | n << 5 | d] { n & mask }
    /// `n & (m >> by)`
    and_x_lsr(n: X, m: X, by: Shift64) -> (d: X)
        "and x{d}, x{n}, x{m}, lsr #{by}" [0x8a400000 | m << 16 | by << 10 | n << 5 | d] { n & m >> by }
    /// The low 32 bits of the product.
    mul_w(n: X, m: X) -> (d: X)
        "mul w{d}, w{n}, w{m}" [0x1b007c00 | m << 16 | n << 5 | d] { (n as u32).wrapping_mul(m as u32) as u64 }
    /// `n ^ (m >> by)`, on the low 32 bits.
    eor_w_lsr(n: X, m: X, by: Left32) -> (d: X)
        "eor w{d}, w{n}, w{m}, lsr #{by}" [0x4a400000 | m << 16 | by << 10 | n << 5 | d] { (n as u32 ^ m as u32 >> by) as u64 }
    /// `n & !m`
    bic_x(n: X, m: X) -> (d: X) "bic x{d}, x{n}, x{m}" [0x8a200000 | m << 16 | n << 5 | d] { n & !m }
    /// `n | !m`
    orn_x(n: X, m: X) -> (d: X) "orn x{d}, x{n}, x{m}" [0xaa200000 | m << 16 | n << 5 | d] { n | !m }
    orr_x(n: X, m: X) -> (d: X) "orr x{d}, x{n}, x{m}" [0xaa000000 | m << 16 | n << 5 | d] { n | m }
    orr_x_imm(n: X, mask: Mask) -> (d: X) "orr x{d}, x{n}, #{mask}" [0xb2400000 | mask | n << 5 | d] { n | mask }
    eor_x(n: X, m: X) -> (d: X) "eor x{d}, x{n}, x{m}" [0xca000000 | m << 16 | n << 5 | d] { n ^ m }
    /// `a` with the lowest 11 bits of `n` as its highest ones.
    with_high_11_x(a: X, n: X) -> (d: X = a) "bfi x{d}, x{n}, #53, #11" [0xb34b2800 | n << 5 | d] { a & ((1 << 53) - 1) | n << 53 }
    /// `a` with the lowest 17 bits of `n` instead of its own.
    with_low_17_x(a: X, n: X) -> (d: X = a) "bfi x{d}, x{n}, #0, #17" [0xb3404000 | n << 5 | d] { a & !0x1ffff | n & 0x1ffff }
    lsl_x(n: X, by: Shift64) -> (d: X)
        "lsl x{d}, x{n}, #{by}" [0xd3400000 | ((64 - by) % 64) << 16 | (63 - by) << 10 | n << 5 | d] { n << by }
    lsr_x(n: X, by: Shift64) -> (d: X) "lsr x{d}, x{n}, #{by}" [0xd340fc00 | by << 16 | n << 5 | d] { n >> by }

    /// The same bytes in the opposite order.
    rev_x(n: X) -> (d: X) "rev x{d}, x{n}" [0xdac00c00 | n << 5 | d] { n.swap_bytes() }
    /// How many of the low bits are 0 before the first one that isn't. 64 if there is none.
    trailing_zeros_x(n: X) -> (d: X)
        "rbit x{d}, x{n}\nclz x{d}, x{d}" [0xdac00000 | n << 5 | d, 0xdac01000 | d << 5 | d] { n.trailing_zeros() as u64 }
    /// How many of the high bits are 0 before the first one that isn't.
    leading_zeros_x(n: X) -> (d: X) "clz x{d}, x{n}" [0xdac01000 | n << 5 | d] { n.leading_zeros() as u64 }
    /// Only looks at the low 6 bits of `by`.
    lsr_x_by(n: X, by: X) -> (d: X) "lsr x{d}, x{n}, x{by}" [0x9ac02400 | by << 16 | n << 5 | d] { n >> (by & 63) }
    /// The same in the other direction.
    lsl_x_by(n: X, by: X) -> (d: X) "lsl x{d}, x{n}, x{by}" [0x9ac02000 | by << 16 | n << 5 | d] { n << (by & 63) }
    /// Moves the bits that are shifted out at the bottom to the top. Only looks at the low 6 bits of `by`.
    ror_x_by(n: X, by: X) -> (d: X) "ror x{d}, x{n}, x{by}" [0x9ac02c00 | by << 16 | n << 5 | d] { n.rotate_right((by & 63) as u32) }
    /// The same for 32 bits, by a constant.
    ror_w(n: X, by: Left32) -> (d: X) "ror w{d}, w{n}, #{by}" [0x13800000 | n << 16 | by << 10 | n << 5 | d] { (n as u32).rotate_right(by as u32) as u64 }
    /// Keeps the sign.
    asr_x(n: X, by: Shift64) -> (d: X)
        "asr x{d}, x{n}, #{by}" [0x9340fc00 | by << 16 | n << 5 | d] { (n as i64 >> by) as u64 }
    /// Only looks at the low 6 bits of `by`.
    asr_x_by(n: X, by: X) -> (d: X) "asr x{d}, x{n}, x{by}" [0x9ac02800 | by << 16 | n << 5 | d] { (n as i64 >> (by & 63)) as u64 }

    /// The given bits, moved to the bottom.
    ubfx_x(n: X, bits: BitRange) -> (d: X) "ubfx x{d}, x{n}, {bits}" [0xd3400000 | bits | n << 5 | d] { bits.of(n) }

    /// 1 if the comparison holds, else 0.
    compare_x(a: X, cond: Cond, b: X) -> (d: X)
        "cmp x{a}, x{b}\ncset x{d}, {cond}"
        [0xeb00001f | b << 16 | a << 5, 0x9a9f07e0 | (cond ^ 1) << 12 | d]
        { cond.holds(a, b) as u64 }
    compare_x_imm(a: X, cond: Cond, imm: U12) -> (d: X)
        "cmp x{a}, #{imm}\ncset x{d}, {cond}"
        [0xf100001f | imm << 10 | a << 5, 0x9a9f07e0 | (cond ^ 1) << 12 | d]
        { cond.holds(a, imm) as u64 }
    /// `-n` if `a` isn't 0, else `n`.
    negate_if_x(n: X, a: X) -> (d: X)
        "cmp x{a}, #0\ncneg x{d}, x{n}, ne"
        [0xf100001f | a << 5, 0xda800400 | n << 16 | n << 5 | d]
        { if a != 0 { n.wrapping_neg() } else { n } }
    /// Without its sign. The smallest number stays as it is.
    abs_x(n: X) -> (d: X)
        "cmp x{n}, #0\ncneg x{d}, x{n}, lt"
        [0xf100001f | n << 5, 0xda80a400 | n << 16 | n << 5 | d]
        { (n as i64).wrapping_abs() as u64 }
    /// Picks `yes` if the comparison holds, else `no`.
    select_x(a: X, cond: Cond, b: X, yes: X, no: X) -> (d: X)
        "cmp x{a}, x{b}\ncsel x{d}, x{yes}, x{no}, {cond}"
        [0xeb00001f | b << 16 | a << 5, 0x9a800000 | no << 16 | cond << 12 | yes << 5 | d]
        { if cond.holds(a, b) { yes } else { no } }
    select_p(a: X, cond: Cond, b: X, yes: P, no: P) -> (d: P)
        "cmp x{a}, x{b}\ncsel x{d}, x{yes}, x{no}, {cond}"
        [0xeb00001f | b << 16 | a << 5, 0x9a800000 | no << 16 | cond << 12 | yes << 5 | d]
        { if cond.holds(a, b) { yes } else { no } }
    /// Picks `yes` if `a` and `b` are the same, else `no`.
    select_same_p(a: P, b: P, yes: P, no: P) -> (d: P)
        "cmp x{a}, x{b}\ncsel x{d}, x{yes}, x{no}, eq"
        [0xeb00001f | b << 16 | a << 5, 0x9a800000 | no << 16 | yes << 5 | d]
        { if a == b { yes } else { no } }
    /// Picks `yes` if any of the bits in the mask are set, else `no`.
    select_bits_p(a: X, mask: Mask, yes: P, no: P) -> (d: P)
        "tst x{a}, #{mask}\ncsel x{d}, x{yes}, x{no}, ne"
        [0xf240001f | mask | a << 5, 0x9a801000 | no << 16 | yes << 5 | d]
        { if a & mask != 0 { yes } else { no } }

    /// 1 if the first number is smaller, else 0. Both have 128 bits, and the high ones come first.
    is_below_xx(a: X, b: X, c: X, d: X) -> (e: X)
        "cmp x{b}, x{d}\nsbcs xzr, x{a}, x{c}\ncset x{e}, lo"
        [0xeb00001f | d << 16 | b << 5, 0xfa00001f | c << 16 | a << 5, 0x9a9f27e0 | e]
        { ((a, b) < (c, d)) as u64 }
    /// `n - m`, or 0 if that's negative.
    sub_or_zero_x(n: X, m: X) -> (d: X)
        "subs x{d}, x{n}, x{m}\ncsel x{d}, x{d}, xzr, hs"
        [0xeb000000 | m << 16 | n << 5 | d, 0x9a9f2000 | d << 5 | d]
        { n.saturating_sub(m) }
    /// `n`, and 1 more if `a > b`.
    add_if_above_x(n: X, a: X, b: X) -> (d: X)
        "cmp x{a}, x{b}\ncinc x{d}, x{n}, hi"
        [0xeb00001f | b << 16 | a << 5, 0x9a809400 | n << 16 | n << 5 | d]
        { n.wrapping_add((a > b) as u64) }
    /// `n` if `a` is 0, else `n - 1`.
    sub_one_unless_zero_x(n: X, a: X) -> (d: X)
        "cmp xzr, x{a}\nsbc x{d}, x{n}, xzr"
        [0xeb0003ff | a << 16, 0xda1f0000 | n << 5 | d]
        { n.wrapping_sub((a != 0) as u64) }
    /// The bits of the closest 64-bit float. Larger numbers never have smaller bits.
    float_bits(n: X) -> (d: X)
        "scvtf d31, x{n}\nfmov x{d}, d31" [0x9e620000 | n << 5 | 31, 0x9e6603e0 | d] { (n as i64 as f64).to_bits() }
    /// One step down a binary tree that's stored level by level: `2 * i`, and 1 more if `a >= b`.
    descend_x(i: X, a: X, b: X) -> (d: X)
        "cmp x{a}, x{b}\nadc x{d}, x{i}, x{i}"
        [0xeb00001f | b << 16 | a << 5, 0x9a000000 | i << 16 | i << 5 | d]
        { i.wrapping_mul(2).wrapping_add((a >= b) as u64) }
    /// The same for numbers with 128 bits, first the high ones of both.
    descend_xx(i: X, a: X, b: X, c: X, d: X) -> (e: X)
        "cmp x{b}, x{d}\nsbcs xzr, x{a}, x{c}\nadc x{e}, x{i}, x{i}"
        [0xeb00001f | d << 16 | b << 5, 0xfa00001f | c << 16 | a << 5, 0x9a000000 | i << 16 | i << 5 | e]
        { i.wrapping_mul(2).wrapping_add(((a, b) >= (c, d)) as u64) }

    // ---- Control flow ----

    /// The sum, and 1 if it takes more than 64 bits, else 0.
    add_x_carry(n: X, m: X) -> (d: X, e: X)
        "adds x{d}, x{n}, x{m}\ncset x{e}, hs" [0xab000000 | m << 16 | n << 5 | d, 0x9a9f37e0 | e]
        { let (sum, is_large) = n.overflowing_add(m); (sum, is_large as u64) }
    /// The difference, and 1 if it's negative for unsigned numbers, else 0.
    sub_x_borrow(n: X, m: X) -> (d: X, e: X)
        "subs x{d}, x{n}, x{m}\ncset x{e}, lo" [0xeb000000 | m << 16 | n << 5 | d, 0x9a9f27e0 | e]
        { let (difference, is_negative) = n.overflowing_sub(m); (difference, is_negative as u64) }
    /// Jumps if the signed sum doesn't fit.
    add_x_checked(n: X, m: X, to: Label) -> (d: X)
        "adds x{d}, x{n}, x{m}\nb.vs {to}" [0xab000000 | m << 16 | n << 5 | d, 0x54000006 | near(to.wrapping_sub(1))]
        { if (n as i64).checked_add(m as i64).is_none() { cpu.jump(to) } n.wrapping_add(m) }
    /// Jumps if the signed difference doesn't fit.
    sub_x_checked(n: X, m: X, to: Label) -> (d: X)
        "subs x{d}, x{n}, x{m}\nb.vs {to}" [0xeb000000 | m << 16 | n << 5 | d, 0x54000006 | near(to.wrapping_sub(1))]
        { if (n as i64).checked_sub(m as i64).is_none() { cpu.jump(to) } n.wrapping_sub(m) }
    /// Jumps if a signed product, given its high and low 64 bits, doesn't fit into the low ones.
    branch_product_overflow(high: X, low: X, to: Label) -> ()
        "cmp x{high}, x{low}, asr #63\nb.ne {to}" [0xeb80fc1f | low << 16 | high << 5, 0x54000001 | near(to.wrapping_sub(1))]
        { if high as i64 != low as i64 >> 63 { cpu.jump(to) } }

    jump(to: Label) -> () "b {to}" [0x14000000 | to & 0x3ffffff] { cpu.jump(to) }
    /// Jumps if the comparison holds.
    branch_x(a: X, cond: Cond, b: X, to: Label) -> ()
        "cmp x{a}, x{b}\nb.{cond} {to}"
        [0xeb00001f | b << 16 | a << 5, 0x54000000 | near(to.wrapping_sub(1)) | cond]
        { if cond.holds(a, b) { cpu.jump(to) } }
    branch_x_imm(a: X, cond: Cond, imm: U12, to: Label) -> ()
        "cmp x{a}, #{imm}\nb.{cond} {to}"
        [0xf100001f | imm << 10 | a << 5, 0x54000000 | near(to.wrapping_sub(1)) | cond]
        { if cond.holds(a, imm) { cpu.jump(to) } }
    /// Jumps if any of these bits is set.
    branch_any_x(a: X, mask: Mask, to: Label) -> ()
        "tst x{a}, #{mask}\nb.ne {to}"
        [0xf240001f | mask | a << 5, 0x54000001 | near(to.wrapping_sub(1))]
        { if a & mask != 0 { cpu.jump(to) } }
    /// Jumps if `a` is larger than its limit, or `b` is smaller than its own, which is at most 31.
    branch_above_or_below_x(a: X, most: U12, b: X, least: Lane<31>, to: Label) -> ()
        "cmp x{a}, #{most}\nccmp x{b}, #{least}, #0, ls\nb.lo {to}"
        [0xf100001f | most << 10 | a << 5, 0xfa409800 | least << 16 | b << 5, 0x54000003 | near(to.wrapping_sub(2))]
        { if a > most || b < least { cpu.jump(to) } }
    branch_zero(a: X, to: Label) -> () "cbz x{a}, {to}" [0xb4000000 | near(to) | a] { if a == 0 { cpu.jump(to) } }
    branch_not_zero(a: X, to: Label) -> () "cbnz x{a}, {to}" [0xb5000000 | near(to) | a] { if a != 0 { cpu.jump(to) } }
    /// Returns `v`. The allocator makes sure that it's in `x0`.
    ret(v: X) -> () "ret" [0xd65f03c0] { cpu.ret(v) }

    // ---- Pointers ----

    add_p(p: P, i: Index) -> (d: P) "add x{d}, x{p}, x{i}" [0x8b000000 | i << 16 | p << 5 | d] { p.wrapping_add(i) }
    add_p_imm(p: P, imm: U12) -> (d: P) "add x{d}, x{p}, #{imm}" [0x91000000 | imm << 10 | p << 5 | d] { p + imm }
    sub_p_imm(p: P, imm: U12) -> (d: P) "sub x{d}, x{p}, #{imm}" [0xd1000000 | imm << 10 | p << 5 | d] { p.wrapping_sub(imm) }
    sub_p(p: P, i: Index) -> (d: P) "sub x{d}, x{p}, x{i}" [0xcb000000 | i << 16 | p << 5 | d] { p.wrapping_sub(i) }
    sub_p_lsr(p: P, m: X, by: Shift64) -> (d: P)
        "sub x{d}, x{p}, x{m}, lsr #{by}" [0xcb400000 | m << 16 | by << 10 | p << 5 | d] { p.wrapping_sub(m >> by) }
    /// Jumps if the comparison holds.
    branch_p(a: P, cond: Cond, b: P, to: Label) -> ()
        "cmp x{a}, x{b}\nb.{cond} {to}"
        [0xeb00001f | b << 16 | a << 5, 0x54000000 | near(to.wrapping_sub(1)) | cond]
        { if cond.holds(a, b) { cpu.jump(to) } }
    /// The distance between two pointers.
    distance(n: P, m: P) -> (d: X) "sub x{d}, x{n}, x{m}" [0xcb000000 | m << 16 | n << 5 | d] { n.wrapping_sub(m) }
    /// Adds an index that counts elements of 1, 2, 4, 8 or 16 bytes.
    add_p_scaled(p: P, i: Index, by: Lane<4>) -> (d: P)
        "add x{d}, x{p}, x{i}, lsl #{by}" [0x8b000000 | i << 16 | by << 10 | p << 5 | d] { p.wrapping_add(i << by) }
    /// `p + i * size`
    madd_p(p: P, i: Index, size: X) -> (d: P)
        "madd x{d}, x{i}, x{size}, x{p}" [0x9b000000 | size << 16 | p << 10 | i << 5 | d] { p.wrapping_add(i.wrapping_mul(size)) }
    ldr_p(p: P, off: Offset8) -> (d: P) "ldr x{d}, [x{p}, #{off}]" [0xf9400000 | off << 10 | p << 5 | d] { cpu.load(p + off) }

    ldp_p(p: P, off: PairOffset8) -> (t: P, u: P)
        "ldp x{t}, x{u}, [x{p}, #{off}]" [0xa9400000 | off << 15 | u << 10 | p << 5 | t] { cpu.load::<[u64; 2]>(p + off).into() }
    stp_p(t: P, u: P, p: P, off: PairOffset8) -> ()
        "stp x{t}, x{u}, [x{p}, #{off}]" [0xa9000000 | off << 15 | u << 10 | p << 5 | t] { cpu.store(p + off, [t, u]) }
    ldr_p_at(p: P, i: Index) -> (d: P)
        "ldr x{d}, [x{p}, x{i}, lsl #3]" [0xf8607800 | i << 16 | p << 5 | d] { cpu.load(p + i * 8) }

    // ---- Loads and stores ----

    ldr_x(p: P, off: Offset8) -> (t: X) "ldr x{t}, [x{p}, #{off}]" [0xf9400000 | off << 10 | p << 5 | t] { cpu.load(p + off) }
    str_x(t: X, p: P, off: Offset8) -> () "str x{t}, [x{p}, #{off}]" [0xf9000000 | off << 10 | p << 5 | t] { cpu.store(p + off, t) }
    str_p(t: P, p: P, off: Offset8) -> () "str x{t}, [x{p}, #{off}]" [0xf9000000 | off << 10 | p << 5 | t] { cpu.store(p + off, t) }
    str_p_at(t: P, p: P, i: Index) -> ()
        "str x{t}, [x{p}, x{i}, lsl #3]" [0xf8207800 | i << 16 | p << 5 | t] { cpu.store(p + i * 8, t) }
    ldr_x_at(p: P, i: Index) -> (t: X)
        "ldr x{t}, [x{p}, x{i}, lsl #3]" [0xf8607800 | i << 16 | p << 5 | t] { cpu.load(p + i * 8) }
    str_x_at(t: X, p: P, i: Index) -> ()
        "str x{t}, [x{p}, x{i}, lsl #3]" [0xf8207800 | i << 16 | p << 5 | t] { cpu.store(p + i * 8, t) }
    /// Loads 64 bits from any offset below 256.
    ldur_x(p: P, off: AnyOffset) -> (t: X) "ldur x{t}, [x{p}, #{off}]" [0xf8400000 | off << 12 | p << 5 | t] { cpu.load(p + off) }
    /// Loads 32 bits without extending the sign, from any offset below 256.
    ldur_w(p: P, off: AnyOffset) -> (t: X)
        "ldur w{t}, [x{p}, #{off}]" [0xb8400000 | off << 12 | p << 5 | t] { cpu.load::<u32>(p + off) as u64 }
    /// Loads 16 bits from any offset below 256.
    ldurh(p: P, off: AnyOffset) -> (t: X)
        "ldurh w{t}, [x{p}, #{off}]" [0x78400000 | off << 12 | p << 5 | t] { cpu.load::<u16>(p + off) as u64 }
    /// Loads 16 bits without extending the sign.
    ldrh_at(p: P, i: Index) -> (t: X)
        "ldrh w{t}, [x{p}, x{i}, lsl #1]" [0x78607800 | i << 16 | p << 5 | t] { cpu.load::<u16>(p + i * 2) as u64 }
    ldrb(p: P, off: Offset1) -> (t: X)
        "ldrb w{t}, [x{p}, #{off}]" [0x39400000 | off << 10 | p << 5 | t] { cpu.load::<u8>(p + off) as u64 }
    ldrb_at(p: P, i: Index) -> (t: X)
        "ldrb w{t}, [x{p}, x{i}]" [0x38606800 | i << 16 | p << 5 | t] { cpu.load::<u8>(p + i) as u64 }
    /// Loads 32 bits without extending the sign.
    ldr_w(p: P, off: Offset4) -> (t: X)
        "ldr w{t}, [x{p}, #{off}]" [0xb9400000 | off << 10 | p << 5 | t] { cpu.load::<u32>(p + off) as u64 }
    /// Loads 32 bits and extends the sign.
    ldrsw(p: P, off: Offset4) -> (t: X)
        "ldrsw x{t}, [x{p}, #{off}]" [0xb9800000 | off << 10 | p << 5 | t] { cpu.load::<i32>(p + off) as u64 }
    /// Stores the low 32 bits.
    str_w(t: X, p: P, off: Offset4) -> () "str w{t}, [x{p}, #{off}]" [0xb9000000 | off << 10 | p << 5 | t] { cpu.store(p + off, t as u32) }
    /// Loads 32 bits without extending the sign.
    ldr_w_at(p: P, i: Index) -> (t: X)
        "ldr w{t}, [x{p}, x{i}, lsl #2]" [0xb8607800 | i << 16 | p << 5 | t] { cpu.load::<u32>(p + i * 4) as u64 }
    /// Loads 32 bits without extending the sign, from an index that counts bytes.
    ldr_w_byte(p: P, i: Index) -> (t: X)
        "ldr w{t}, [x{p}, x{i}]" [0xb8606800 | i << 16 | p << 5 | t] { cpu.load::<u32>(p + i) as u64 }
    /// The same with 64 bits.
    ldr_x_byte(p: P, i: Index) -> (t: X)
        "ldr x{t}, [x{p}, x{i}]" [0xf8606800 | i << 16 | p << 5 | t] { cpu.load::<u64>(p + i) }
    /// Loads 32 bits and extends the sign.
    ldrsw_at(p: P, i: Index) -> (t: X)
        "ldrsw x{t}, [x{p}, x{i}, lsl #2]" [0xb8a07800 | i << 16 | p << 5 | t] { cpu.load::<i32>(p + i * 4) as u64 }

    /// Stores the low 32 bits.
    str_w_at(t: X, p: P, i: Index) -> ()
        "str w{t}, [x{p}, x{i}, lsl #2]" [0xb8207800 | i << 16 | p << 5 | t] { cpu.store(p + i * 4, t as u32) }
    /// Stores the low 16 bits.
    strh(t: X, p: P, off: Offset2) -> () "strh w{t}, [x{p}, #{off}]" [0x79000000 | off << 10 | p << 5 | t] { cpu.store(p + off, t as u16) }
    /// The same for the low 8 bits.
    strb(t: X, p: P, off: Offset1) -> () "strb w{t}, [x{p}, #{off}]" [0x39000000 | off << 10 | p << 5 | t] { cpu.store(p + off, t as u8) }
    /// Gets a cache line that's needed soon. It can have any address.
    prefetch(p: P, off: Offset8) -> () "prfm pldl1keep, [x{p}, #{off}]" [0xf9800000 | off << 10 | p << 5] {}
    ldp_x(p: P, off: PairOffset8) -> (t: X, u: X)
        "ldp x{t}, x{u}, [x{p}, #{off}]" [0xa9400000 | off << 15 | u << 10 | p << 5 | t] { cpu.load::<[u64; 2]>(p + off).into() }
    stp_x(t: X, u: X, p: P, off: PairOffset8) -> ()
        "stp x{t}, x{u}, [x{p}, #{off}]" [0xa9000000 | off << 15 | u << 10 | p << 5 | t] { cpu.store(p + off, [t, u]) }
    /// Stores the low 32 bits of both.
    stp_w(t: X, u: X, p: P, off: PairOffset4) -> ()
        "stp w{t}, w{u}, [x{p}, #{off}]" [0x29000000 | off << 15 | u << 10 | p << 5 | t] { cpu.store(p + off, [t as u32, u as u32]) }

    ldr_q(p: P, off: Offset16) -> (t: Q) "ldr q{t}, [x{p}, #{off}]" [0x3dc00000 | off << 10 | p << 5 | t] { cpu.load(p + off) }
    /// Loads from any offset below 256.
    ldur_q(p: P, off: AnyOffset) -> (t: Q) "ldur q{t}, [x{p}, #{off}]" [0x3cc00000 | off << 12 | p << 5 | t] { cpu.load(p + off) }
    ldr_q_at(p: P, i: Index) -> (t: Q)
        "ldr q{t}, [x{p}, x{i}, lsl #4]" [0x3ce07800 | i << 16 | p << 5 | t] { cpu.load(p + i * 16) }
    /// From an index that counts bytes.
    ldr_q_byte(p: P, i: Index) -> (t: Q) "ldr q{t}, [x{p}, x{i}]" [0x3ce06800 | i << 16 | p << 5 | t] { cpu.load(p + i) }
    str_q_byte(t: Q, p: P, i: Index) -> () "str q{t}, [x{p}, x{i}]" [0x3ca06800 | i << 16 | p << 5 | t] { cpu.store(p + i, t) }
    str_q(t: Q, p: P, off: Offset16) -> () "str q{t}, [x{p}, #{off}]" [0x3d800000 | off << 10 | p << 5 | t] { cpu.store(p + off, t) }
    ldp_q(p: P, off: PairOffset16) -> (t: Q, u: Q)
        "ldp q{t}, q{u}, [x{p}, #{off}]" [0xad400000 | off << 15 | u << 10 | p << 5 | t] { (cpu.load(p + off), cpu.load(p + off + 16)) }
    stp_q(t: Q, u: Q, p: P, off: PairOffset16) -> ()
        "stp q{t}, q{u}, [x{p}, #{off}]" [0xad000000 | off << 15 | u << 10 | p << 5 | t] { cpu.store(p + off, t); cpu.store(p + off + 16, u) }

    /// Loads one byte into all lanes.
    ld1r_16b(p: P) -> (t: B16) "ld1r {{v{t}.16b}}, [x{p}]" [0x4d40c000 | p << 5 | t] { [cpu.load(p); 16] }

    // ---- Moving between registers ----

    mov_q(n: Q) -> (d: Q) "mov v{d}.16b, v{n}.16b" [0x4ea01c00 | n << 16 | n << 5 | d] { n }
    /// The high lane.
    umov_x_high(n: D2) -> (d: X) "mov x{d}, v{n}.d[1]" [0x4e183c00 | n << 5 | d] { n[1] }
    /// The low 64 bits.
    fmov_x_d(n: D) -> (d: X) "fmov x{d}, d{n}" [0x9e660000 | n << 5 | d] { n }
    /// The first lane, with its sign extended.
    smov_x_s(n: S4) -> (d: X) "smov x{d}, v{n}.s[0]" [0x4e042c00 | n << 5 | d] { n[0] as i32 as u64 }
    /// Clears the high 64 bits.
    fmov_d_x(n: X) -> (d: D) "fmov d{d}, x{n}" [0x9e670000 | n << 5 | d] { n }
    dup_16b(n: X) -> (d: B16) "dup v{d}.16b, w{n}" [0x4e010c00 | n << 5 | d] { [n as u8; 16] }
    dup_8h(n: X) -> (d: H8) "dup v{d}.8h, w{n}" [0x4e020c00 | n << 5 | d] { [n as u16; 8] }
    dup_4s(n: X) -> (d: S4) "dup v{d}.4s, w{n}" [0x4e040c00 | n << 5 | d] { [n as u32; 4] }
    dup_2d(n: X) -> (d: D2) "dup v{d}.2d, x{n}" [0x4e080c00 | n << 5 | d] { [n; 2] }
    dup_lane_4s(n: S4, lane: Lane<3>) -> (d: S4)
        "dup v{d}.4s, v{n}.s[{lane}]" [0x4e040400 | lane << 19 | n << 5 | d] { [n[lane as usize]; 4] }
    dup_lane_2d(n: D2, lane: Lane<1>) -> (d: D2)
        "dup v{d}.2d, v{n}.d[{lane}]" [0x4e080400 | lane << 20 | n << 5 | d] { [n[lane as usize]; 2] }
    /// Replaces the high lane.
    ins_high(a: D2, n: X) -> (d: D2 = a) "mov v{d}.d[1], x{n}" [0x4e181c00 | n << 5 | d] { [a[0], n] }

    // ---- Vector arithmetic ----

    add_16b(n: B16, m: B16) -> (d: B16)
        "add v{d}.16b, v{n}.16b, v{m}.16b" [0x4e208400 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i])) }
    sub_16b(n: B16, m: B16) -> (d: B16)
        "sub v{d}.16b, v{n}.16b, v{m}.16b" [0x6e208400 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_sub(m[i])) }
    ushr_16b(n: B16, by: Right8) -> (d: B16)
        "ushr v{d}.16b, v{n}.16b, #{by}" [0x6f000400 | (16 - by) << 16 | n << 5 | d] { n.map(|n| (n as u32 >> by) as u8) }
    ushr_8h(n: H8, by: Right16) -> (d: H8)
        "ushr v{d}.8h, v{n}.8h, #{by}" [0x6f000400 | (32 - by) << 16 | n << 5 | d] { n.map(|n| (n as u32 >> by) as u16) }
    /// The bits of `n` further to the left. Below them, those of `a` stay.
    sli_16b(a: B16, n: B16, by: Lane<7>) -> (d: B16 = a)
        "sli v{d}.16b, v{n}.16b, #{by}" [0x6f005400 | (8 + by) << 16 | n << 5 | d] { from_fn(|i| n[i] << by | a[i] & ((1 << by) - 1)) }
    sli_8h(a: H8, n: H8, by: Lane<15>) -> (d: H8 = a)
        "sli v{d}.8h, v{n}.8h, #{by}" [0x6f005400 | (16 + by) << 16 | n << 5 | d] { from_fn(|i| n[i] << by | a[i] & ((1 << by) - 1)) }
    sli_4s(a: S4, n: S4, by: Lane<31>) -> (d: S4 = a)
        "sli v{d}.4s, v{n}.4s, #{by}" [0x6f005400 | (32 + by) << 16 | n << 5 | d] { from_fn(|i| n[i] << by | a[i] & ((1 << by) - 1)) }
    sli_2d(a: D2, n: D2, by: Lane<63>) -> (d: D2 = a)
        "sli v{d}.2d, v{n}.2d, #{by}" [0x6f005400 | (64 + by) << 16 | n << 5 | d] { from_fn(|i| n[i] << by | a[i] & ((1 << by) - 1)) }
    /// The low product of each lane.
    mul_16b(n: B16, m: B16) -> (d: B16)
        "mul v{d}.16b, v{n}.16b, v{m}.16b" [0x4e209c00 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_mul(m[i])) }
    mul_8h(n: H8, m: H8) -> (d: H8)
        "mul v{d}.8h, v{n}.8h, v{m}.8h" [0x4e609c00 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_mul(m[i])) }
    /// The sums of neighboring lanes, which are unsigned.
    uaddlp_8h(n: B16) -> (d: H8)
        "uaddlp v{d}.8h, v{n}.16b" [0x6e202800 | n << 5 | d] { from_fn(|i| n[2 * i] as u16 + n[2 * i + 1] as u16) }
    uaddlp_4s(n: H8) -> (d: S4)
        "uaddlp v{d}.4s, v{n}.8h" [0x6e602800 | n << 5 | d] { from_fn(|i| n[2 * i] as u32 + n[2 * i + 1] as u32) }
    uaddlp_2d(n: S4) -> (d: D2)
        "uaddlp v{d}.2d, v{n}.4s" [0x6ea02800 | n << 5 | d] { from_fn(|i| n[2 * i] as u64 + n[2 * i + 1] as u64) }
    /// The low 8 bits of each lane after shifting it. If all bits of each byte are the same, shifting by 4 leaves 4 bits of
    /// each byte.
    shrn_8b(n: H8, by: Right8) -> (d: D)
        "shrn v{d}.8b, v{n}.8h, #{by}" [0x0f008400 | (16 - by) << 16 | n << 5 | d]
        { u64::from_le_bytes(n.map(|n| (n >> by) as u8)) }
    /// The four bits in the middle of each pair of bytes. If all bits of each byte are the same, these are four bits for each
    /// byte.
    nibbles_16b(n: B16) -> (d: D) "shrn v{d}.8b, v{n}.8h, #4" [0x0f0c8400 | n << 5 | d]
        { (0..8).fold(0, |all, i| all | (((n[2 * i] as u64 | (n[2 * i + 1] as u64) << 8) >> 4 & 0xff) << (8 * i))) }
    /// How many bits are set in each byte.
    cnt_8b(n: D) -> (d: D) "cnt v{d}.8b, v{n}.8b" [0x0e205800 | n << 5 | d]
        { u64::from_le_bytes(n.to_le_bytes().map(|byte| byte.count_ones() as u8)) }
    cnt_16b(n: B16) -> (d: B16) "cnt v{d}.16b, v{n}.16b" [0x4e205800 | n << 5 | d] { n.map(|byte| byte.count_ones() as u8) }
    /// The sums of neighboring lanes of `n`, then those of `m`.
    addp_16b(n: B16, m: B16) -> (d: B16)
        "addp v{d}.16b, v{n}.16b, v{m}.16b" [0x4e20bc00 | m << 16 | n << 5 | d]
        { from_fn(|i| { let from = if i < 8 { n } else { m }; from[i % 8 * 2].wrapping_add(from[i % 8 * 2 + 1]) }) }
    /// The sum of all lanes, which are unsigned.
    uaddlv_16b(n: B16) -> (d: D) "uaddlv h{d}, v{n}.16b" [0x6e303800 | n << 5 | d] { n.iter().map(|&n| n as u64).sum() }
    add_8h(n: H8, m: H8) -> (d: H8)
        "add v{d}.8h, v{n}.8h, v{m}.8h" [0x4e608400 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i])) }
    add_4s(n: S4, m: S4) -> (d: S4)
        "add v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea08400 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i])) }
    add_2d(n: D2, m: D2) -> (d: D2)
        "add v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee08400 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i])) }
    sub_4s(n: S4, m: S4) -> (d: S4)
        "sub v{d}.4s, v{n}.4s, v{m}.4s" [0x6ea08400 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_sub(m[i])) }
    mul_4s(n: S4, m: S4) -> (d: S4)
        "mul v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea09c00 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_mul(m[i])) }
    ushr_4s(n: S4, by: Right32) -> (d: S4)
        "ushr v{d}.4s, v{n}.4s, #{by}" [0x6f000400 | (64 - by) << 16 | n << 5 | d] { n.map(|n| (n as u64 >> by) as u32) }
    ushr_2d(n: D2, by: Right64) -> (d: D2)
        "ushr v{d}.2d, v{n}.2d, #{by}" [0x6f000400 | (128 - by) << 16 | n << 5 | d] { n.map(|n| (n as u128 >> by) as u64) }
    sshr_4s(n: S4, by: Right32) -> (d: S4)
        "sshr v{d}.4s, v{n}.4s, #{by}" [0x4f000400 | (64 - by) << 16 | n << 5 | d] { n.map(|n| (n as i32 as i64 >> by) as u32) }
    sshr_2d(n: D2, by: Right64) -> (d: D2)
        "sshr v{d}.2d, v{n}.2d, #{by}" [0x4f000400 | (128 - by) << 16 | n << 5 | d] { n.map(|n| (n as i64 as i128 >> by) as u64) }
    sub_2d(n: D2, m: D2) -> (d: D2)
        "sub v{d}.2d, v{n}.2d, v{m}.2d" [0x6ee08400 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_sub(m[i])) }
    /// Adds the low half of `m`, which is unsigned, to wider lanes.
    uaddw_8h(n: H8, m: B16) -> (d: H8) "uaddw v{d}.8h, v{n}.8h, v{m}.8b" [0x2e201000 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i] as u16)) }
    uaddw_4s(n: S4, m: H8) -> (d: S4) "uaddw v{d}.4s, v{n}.4s, v{m}.4h" [0x2e601000 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i] as u32)) }
    uaddw_2d(n: D2, m: S4) -> (d: D2) "uaddw v{d}.2d, v{n}.2d, v{m}.2s" [0x2ea01000 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i] as u64)) }
    /// The same with the high half.
    uaddw2_8h(n: H8, m: B16) -> (d: H8) "uaddw2 v{d}.8h, v{n}.8h, v{m}.16b" [0x6e201000 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i + 8] as u16)) }
    uaddw2_4s(n: S4, m: H8) -> (d: S4) "uaddw2 v{d}.4s, v{n}.4s, v{m}.8h" [0x6e601000 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i + 4] as u32)) }
    uaddw2_2d(n: D2, m: S4) -> (d: D2) "uaddw2 v{d}.2d, v{n}.2d, v{m}.4s" [0x6ea01000 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i + 2] as u64)) }
    /// Adds neighboring lanes, which are signed, to the wider lanes of `a`.
    sadalp_2d(a: D2, n: S4) -> (d: D2 = a)
        "sadalp v{d}.2d, v{n}.4s" [0x4ea06800 | n << 5 | d]
        { from_fn(|i| a[i].wrapping_add((n[2 * i] as i32 as i64 + n[2 * i + 1] as i32 as i64) as u64)) }
    /// Adds neighboring lanes, which are unsigned, to the wider lanes of `a`.
    uadalp_2d(a: D2, n: S4) -> (d: D2 = a)
        "uadalp v{d}.2d, v{n}.4s" [0x6ea06800 | n << 5 | d]
        { from_fn(|i| a[i].wrapping_add(n[2 * i] as u64 + n[2 * i + 1] as u64)) }
    /// Adds the sums of four neighboring products to the wider lanes of `a`.
    udot_4s(a: S4, n: B16, m: B16) -> (d: S4 = a)
        "udot v{d}.4s, v{n}.16b, v{m}.16b" [0x6e809400 | m << 16 | n << 5 | d]
        { from_fn(|i| (0..4).fold(a[i], |sum, k| sum.wrapping_add(n[4 * i + k] as u32 * m[4 * i + k] as u32))) }
    /// The sum of both lanes.
    addp_d(n: D2) -> (d: D) "addp d{d}, v{n}.2d" [0x5ef1b800 | n << 5 | d] { n[0].wrapping_add(n[1]) }
    /// The sum of all lanes, which are unsigned.
    uaddlv_4s(n: S4) -> (d: D) "uaddlv d{d}, v{n}.4s" [0x6eb03800 | n << 5 | d] { n.iter().map(|&n| n as u64).sum() }
    /// The largest lane.
    umaxv_4s(n: S4) -> (d: D) "umaxv s{d}, v{n}.4s" [0x6eb0a800 | n << 5 | d] { n.into_iter().max().unwrap() as u64 }
    ushl_4s(n: S4, by: S4) -> (d: S4)
        "ushl v{d}.4s, v{n}.4s, v{by}.4s" [0x6ea04400 | by << 16 | n << 5 | d] { from_fn(|i| shift32(n[i], by[i])) }
    ushl_2d(n: D2, by: D2) -> (d: D2)
        "ushl v{d}.2d, v{n}.2d, v{by}.2d" [0x6ee04400 | by << 16 | n << 5 | d] { from_fn(|i| shift64(n[i], by[i])) }
    /// The same, but the sign stays.
    sshl_4s(n: S4, by: S4) -> (d: S4)
        "sshl v{d}.4s, v{n}.4s, v{by}.4s" [0x4ea04400 | by << 16 | n << 5 | d] { from_fn(|i| shift32_signed(n[i], by[i])) }
    sshl_2d(n: D2, by: D2) -> (d: D2)
        "sshl v{d}.2d, v{n}.2d, v{by}.2d" [0x4ee04400 | by << 16 | n << 5 | d] { from_fn(|i| shift64_signed(n[i], by[i])) }

    /// Adds neighboring bits of `n` that were shifted, with their sign, to the lanes of `a`.
    ssra_2d(a: D2, n: D2, by: Right64) -> (d: D2 = a)
        "ssra v{d}.2d, v{n}.2d, #{by}" [0x4f001400 | (128 - by) << 16 | n << 5 | d]
        { from_fn(|i| a[i].wrapping_add((wide(n[i]) >> by) as u64)) }
    usra_2d(a: D2, n: D2, by: Right64) -> (d: D2 = a)
        "usra v{d}.2d, v{n}.2d, #{by}" [0x6f001400 | (128 - by) << 16 | n << 5 | d]
        { from_fn(|i| a[i].wrapping_add((n[i] as u128 >> by) as u64)) }
    smax_4s(n: S4, m: S4) -> (d: S4)
        "smax v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea06400 | m << 16 | n << 5 | d] { from_fn(|i| (n[i] as i32).max(m[i] as i32) as u32) }
    smin_4s(n: S4, m: S4) -> (d: S4)
        "smin v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea06c00 | m << 16 | n << 5 | d] { from_fn(|i| (n[i] as i32).min(m[i] as i32) as u32) }
    /// The same for numbers without a sign.
    umin_4s(n: S4, m: S4) -> (d: S4)
        "umin v{d}.4s, v{n}.4s, v{m}.4s" [0x6ea06c00 | m << 16 | n << 5 | d] { from_fn(|i| n[i].min(m[i])) }
    /// Without their signs. The smallest number stays as it is.
    abs_4s(n: S4) -> (d: S4) "abs v{d}.4s, v{n}.4s" [0x4ea0b800 | n << 5 | d] { n.map(|n| (n as i32).wrapping_abs() as u32) }
    abs_2d(n: D2) -> (d: D2) "abs v{d}.2d, v{n}.2d" [0x4ee0b800 | n << 5 | d] { n.map(|n| (n as i64).wrapping_abs() as u64) }

    // ---- Vector arithmetic with wider results. `2` is for the high lanes of the inputs ----

    saddl_2d(n: S4, m: S4) -> (d: D2)
        "saddl v{d}.2d, v{n}.2s, v{m}.2s" [0x0ea00000 | m << 16 | n << 5 | d] { from_fn(|i| (n[i] as i32 as i64 + m[i] as i32 as i64) as u64) }
    saddl2_2d(n: S4, m: S4) -> (d: D2)
        "saddl2 v{d}.2d, v{n}.4s, v{m}.4s" [0x4ea00000 | m << 16 | n << 5 | d]
        { from_fn(|i| (n[i + 2] as i32 as i64 + m[i + 2] as i32 as i64) as u64) }
    ssubl_2d(n: S4, m: S4) -> (d: D2)
        "ssubl v{d}.2d, v{n}.2s, v{m}.2s" [0x0ea02000 | m << 16 | n << 5 | d] { from_fn(|i| (n[i] as i32 as i64 - m[i] as i32 as i64) as u64) }
    ssubl2_2d(n: S4, m: S4) -> (d: D2)
        "ssubl2 v{d}.2d, v{n}.4s, v{m}.4s" [0x4ea02000 | m << 16 | n << 5 | d]
        { from_fn(|i| (n[i + 2] as i32 as i64 - m[i + 2] as i32 as i64) as u64) }
    /// Adds the low lanes of `m` to those of `n`.
    saddw_2d(n: D2, m: S4) -> (d: D2)
        "saddw v{d}.2d, v{n}.2d, v{m}.2s" [0x0ea01000 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i] as i32 as u64)) }
    saddw2_2d(n: D2, m: S4) -> (d: D2)
        "saddw2 v{d}.2d, v{n}.2d, v{m}.4s" [0x4ea01000 | m << 16 | n << 5 | d] { from_fn(|i| n[i].wrapping_add(m[i + 2] as i32 as u64)) }
    smull_2d(n: S4, m: S4) -> (d: D2)
        "smull v{d}.2d, v{n}.2s, v{m}.2s" [0x0ea0c000 | m << 16 | n << 5 | d] { from_fn(|i| (n[i] as i32 as i64 * m[i] as i32 as i64) as u64) }
    smull2_2d(n: S4, m: S4) -> (d: D2)
        "smull2 v{d}.2d, v{n}.4s, v{m}.4s" [0x4ea0c000 | m << 16 | n << 5 | d]
        { from_fn(|i| (n[i + 2] as i32 as i64 * m[i + 2] as i32 as i64) as u64) }
    umull_2d(n: S4, m: S4) -> (d: D2)
        "umull v{d}.2d, v{n}.2s, v{m}.2s" [0x2ea0c000 | m << 16 | n << 5 | d] { from_fn(|i| n[i] as u64 * m[i] as u64) }
    umull2_2d(n: S4, m: S4) -> (d: D2)
        "umull2 v{d}.2d, v{n}.4s, v{m}.4s" [0x6ea0c000 | m << 16 | n << 5 | d] { from_fn(|i| n[i + 2] as u64 * m[i + 2] as u64) }

    // ---- Vector arithmetic that saturates: a number that doesn't fit becomes the closest one that does.
    // ---- The CPU remembers whether that has happened. That flag isn't part of the IR, so nothing keeps
    // ---- these from being moved across the ones that clear or read it. But no part of this crate does.

    sqadd_4s(n: S4, m: S4) -> (d: S4)
        "sqadd v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea00c00 | m << 16 | n << 5 | d]
        { saturate32(cpu, from_fn(|i| n[i] as i32 as i128 + m[i] as i32 as i128)) }
    sqadd_2d(n: D2, m: D2) -> (d: D2)
        "sqadd v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee00c00 | m << 16 | n << 5 | d] { saturate64(cpu, from_fn(|i| wide(n[i]) + wide(m[i]))) }
    sqsub_4s(n: S4, m: S4) -> (d: S4)
        "sqsub v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea02c00 | m << 16 | n << 5 | d]
        { saturate32(cpu, from_fn(|i| n[i] as i32 as i128 - m[i] as i32 as i128)) }
    sqsub_2d(n: D2, m: D2) -> (d: D2)
        "sqsub v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee02c00 | m << 16 | n << 5 | d] { saturate64(cpu, from_fn(|i| wide(n[i]) - wide(m[i]))) }
    /// For unsigned numbers.
    uqadd_2d(n: D2, m: D2) -> (d: D2)
        "uqadd v{d}.2d, v{n}.2d, v{m}.2d" [0x6ee00c00 | m << 16 | n << 5 | d]
        { saturate(cpu, from_fn(|i| n[i] as i128 + m[i] as i128), u64::MIN, u64::MAX) }
    /// Makes both lanes half as wide, in the low half of the result.
    sqxtn_2s(n: D2) -> (d: S4)
        "sqxtn v{d}.2s, v{n}.2d" [0x0ea14800 | n << 5 | d] { let [a, b] = saturate32(cpu, n.map(wide)); [a, b, 0, 0] }
    /// The same, but for the high half of `a`.
    sqxtn2_4s(a: S4, n: D2) -> (d: S4 = a)
        "sqxtn2 v{d}.4s, v{n}.2d" [0x4ea14800 | n << 5 | d] { let [c, d] = saturate32(cpu, n.map(wide)); [a[0], a[1], c, d] }
    /// Clears the flag.
    clear_saturated() -> () "msr fpsr, xzr" [0xd51b443f] { cpu.set_saturated(false) }
    /// 1 if a number didn't fit since the flag was cleared, else 0.
    saturated() -> (d: X) "mrs x{d}, fpsr\nubfx x{d}, x{d}, #27, #1" [0xd53b4420 | d, 0xd35b6c00 | d << 5 | d] { cpu.is_saturated() as u64 }

    // ---- Single floats ----

    /// From a signed integer.
    scvtf_d(n: X) -> (d: D) "scvtf d{d}, x{n}" [0x9e620000 | n << 5 | d] { (n as i64 as f64).to_bits() }
    /// From an unsigned number of which the low 32 bits come after the point.
    ucvtf_d(n: X) -> (d: D) "ucvtf d{d}, x{n}" [0x9e630000 | n << 5 | d] { (n as f64).to_bits() }
    ucvtf_d_fixed(n: X) -> (d: D) "ucvtf d{d}, x{n}, #32" [0x9e438000 | n << 5 | d] { (n as f64 / (1u64 << 32) as f64).to_bits() }
    fadd_d(n: D, m: D) -> (d: D)
        "fadd d{d}, d{n}, d{m}" [0x1e602800 | m << 16 | n << 5 | d] { floats::or_nan64(float(n) + float(m), &[n, m]) }
    fmul_d(n: D, m: D) -> (d: D)
        "fmul d{d}, d{n}, d{m}" [0x1e600800 | m << 16 | n << 5 | d] { floats::or_nan64(float(n) * float(m), &[n, m]) }
    fdiv_d(n: D, m: D) -> (d: D)
        "fdiv d{d}, d{n}, d{m}" [0x1e601800 | m << 16 | n << 5 | d] { floats::or_nan64(float(n) / float(m), &[n, m]) }
    ldr_d(p: P, off: Offset8) -> (t: D) "ldr d{t}, [x{p}, #{off}]" [0xfd400000 | off << 10 | p << 5 | t] { cpu.load(p + off) }
    str_d(t: D, p: P, off: Offset8) -> () "str d{t}, [x{p}, #{off}]" [0xfd000000 | off << 10 | p << 5 | t] { cpu.store(p + off, t) }
    /// The high lane.
    str_d_high(t: D2, p: P) -> () "st1 {{v{t}.d}}[1], [x{p}]" [0x4d008400 | p << 5 | t] { cpu.store(p, t[1]) }

    ldr_d_at(p: P, i: Index) -> (t: D)
        "ldr d{t}, [x{p}, x{i}, lsl #3]" [0xfc607800 | i << 16 | p << 5 | t] { cpu.load(p + i * 8) }
    /// Loads the first lane, and clears the others.
    ldr_s_at(p: P, i: Index) -> (t: S4)
        "ldr s{t}, [x{p}, x{i}, lsl #2]" [0xbc607800 | i << 16 | p << 5 | t] { [cpu.load(p + i * 4), 0, 0, 0] }

    // ---- Vectors of floats ----

    fadd_4s(n: S4, m: S4) -> (d: S4)
        "fadd v{d}.4s, v{n}.4s, v{m}.4s" [0x4e20d400 | m << 16 | n << 5 | d] { floats32(n, m, |n, m| n + m) }
    fadd_2d(n: D2, m: D2) -> (d: D2)
        "fadd v{d}.2d, v{n}.2d, v{m}.2d" [0x4e60d400 | m << 16 | n << 5 | d] { floats64(n, m, |n, m| n + m) }
    fsub_4s(n: S4, m: S4) -> (d: S4)
        "fsub v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea0d400 | m << 16 | n << 5 | d] { floats32(n, m, |n, m| n - m) }
    fsub_2d(n: D2, m: D2) -> (d: D2)
        "fsub v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee0d400 | m << 16 | n << 5 | d] { floats64(n, m, |n, m| n - m) }
    fabd_4s(n: S4, m: S4) -> (d: S4)
        "fabd v{d}.4s, v{n}.4s, v{m}.4s" [0x6ea0d400 | m << 16 | n << 5 | d] { floats32(n, m, |n, m| n - m).map(|d| d & !(1 << 31)) }
    fabd_2d(n: D2, m: D2) -> (d: D2)
        "fabd v{d}.2d, v{n}.2d, v{m}.2d" [0x6ee0d400 | m << 16 | n << 5 | d] { floats64(n, m, |n, m| n - m).map(|d| d & !(1 << 63)) }
    fmul_4s(n: S4, m: S4) -> (d: S4)
        "fmul v{d}.4s, v{n}.4s, v{m}.4s" [0x6e20dc00 | m << 16 | n << 5 | d] { floats32(n, m, |n, m| n * m) }
    fmul_2d(n: D2, m: D2) -> (d: D2)
        "fmul v{d}.2d, v{n}.2d, v{m}.2d" [0x6e60dc00 | m << 16 | n << 5 | d] { floats64(n, m, |n, m| n * m) }
    fdiv_4s(n: S4, m: S4) -> (d: S4)
        "fdiv v{d}.4s, v{n}.4s, v{m}.4s" [0x6e20fc00 | m << 16 | n << 5 | d] { floats32(n, m, |n, m| n / m) }
    fdiv_2d(n: D2, m: D2) -> (d: D2)
        "fdiv v{d}.2d, v{n}.2d, v{m}.2d" [0x6e60fc00 | m << 16 | n << 5 | d] { floats64(n, m, |n, m| n / m) }
    /// `n * m`, without rounding before it's added to `a`.
    fmla_2d(a: D2, n: D2, m: D2) -> (d: D2 = a)
        "fmla v{d}.2d, v{n}.2d, v{m}.2d" [0x4e60cc00 | m << 16 | n << 5 | d]
        { from_fn(|i| floats::multiply_add(a[i], n[i], m[i])) }
    fmla_4s(a: S4, n: S4, m: S4) -> (d: S4 = a)
        "fmla v{d}.4s, v{n}.4s, v{m}.4s" [0x4e20cc00 | m << 16 | n << 5 | d]
        { from_fn(|i| floats::multiply_add32(a[i], n[i], m[i])) }
    /// The same, but with the sign of `n * m` changed.
    fmls_2d(a: D2, n: D2, m: D2) -> (d: D2 = a)
        "fmls v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee0cc00 | m << 16 | n << 5 | d]
        { from_fn(|i| floats::multiply_subtract(a[i], n[i], m[i])) }
    /// NaN if one of the two is, and -0 is smaller than 0.
    fmin_2d(n: D2, m: D2) -> (d: D2)
        "fmin v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee0f400 | m << 16 | n << 5 | d] { from_fn(|i| floats::smaller(n[i], m[i])) }
    fmax_2d(n: D2, m: D2) -> (d: D2)
        "fmax v{d}.2d, v{n}.2d, v{m}.2d" [0x4e60f400 | m << 16 | n << 5 | d] { from_fn(|i| floats::larger(n[i], m[i])) }
    /// The sum of both lanes.
    faddp_d(n: D2) -> (d: D) "faddp d{d}, v{n}.2d" [0x7e70d800 | n << 5 | d] { floats::or_nan64(float(n[0]) + float(n[1]), &n) }
    /// The remainder of `n / m` with the sign of `n`, like `%` in Rust. It's exact, but NaN if `n / m` is too large for a
    /// float.
    ///
    /// This is a loop, but a single round is enough unless the quotient has more bits than a float. In that case, `n - q * m`
    /// is only smaller than `n`, and not yet smaller than `m`. As `n / m` can be rounded up, the rest can end up below 0.
    /// Nothing is divided if `m` is larger than `n` in both lanes.
    remainder_2d(n: D2, m: D2) -> (d: D2)
        "movi v29.2d, #0\nfsub v29.2d, v{m}.2d, v29.2d\nmov v31.16b, v{n}.16b\nfacgt v30.2d, v29.2d, v{n}.2d\nmvn v30.16b, v30.16b\naddp d30, v30.2d\nfcmp d30, #0.0\nb.eq #76\nfabs v28.2d, v{n}.2d\nfdiv v30.2d, v28.2d, v29.2d\nfrintz v30.2d, v30.2d\nmov v31.16b, v28.16b\nfmls v31.2d, v30.2d, v29.2d\nfacgt v30.2d, v29.2d, v28.2d\nbif v28.16b, v31.16b, v30.16b\nfacge v30.2d, v28.2d, v29.2d\naddp d30, v30.2d\nfcmp d30, #0.0\nb.ne #-36\nfcmlt v30.2d, v28.2d, #0.0\nfabs v29.2d, v29.2d\nand v30.16b, v30.16b, v29.16b\nfadd v28.2d, v28.2d, v30.2d\nmovi v31.2d, #0\nfneg v31.2d, v31.2d\nbsl v31.16b, v{n}.16b, v28.16b\nmov v{d}.16b, v31.16b"
        // Subtracting 0 only changes which NaN is the result, so that it doesn't depend on the other lane.
        [0x6f00e41d, 0x4efdd41d | m << 5, 0x4ea01c1f | n << 16 | n << 5, 0x6ee0efbe | n << 16, 0x6e205bde, 0x5ef1bbde, 0x1e6023c8, 0x54000000 | near(19),
         0x4ee0f81c | n << 5,
         0x6e7dff9e, 0x4ee19bde, 0x4ebc1f9f, 0x4efdcfdf, 0x6efcefbe, 0x6efe1ffc, 0x6e7def9e, 0x5ef1bbde, 0x1e6023c8, 0x54000001 | near(9u32.wrapping_neg()),
         0x4ee0eb9e, 0x4ee0fbbd, 0x4e3d1fde, 0x4e7ed79c, 0x6f00e41f, 0x6ee0fbff, 0x6e7c1c1f | n << 5, 0x4ebf1fe0 | d]
        { from_fn(|i| if (float(n[i]) / float(m[i])).is_infinite() { floats::NAN | n[i] & 1 << 63 } else { floats::remainder(n[i], m[i]) }) }
    /// If `any` isn't 0, some lane of `x` is so rare that a function in Rust has to calculate its result. `p` is the address of the [`RareLanes`] with this function, which gets both
    /// lanes. In the usual case, this is a single branch.
    rare_2d(any: X, x: D2, result: D2, p: P) -> (d: D2 = result)
        "cbz x{any}, #36\nstr x30, [sp, #-16]!\nmov v28.16b, v{x}.16b\nmov v29.16b, v{d}.16b\nfmov d31, x{p}\nldr x30, [x{p}]\nblr x30\nmov v{d}.16b, v29.16b\nldr x30, [sp], #16"
        [0xb4000000 | near(9) | any, 0xf81f0ffe, 0x4ea01c1c | x << 16 | x << 5, 0x4ea01c1d | d << 16 | d << 5, 0x9e67001f | p << 5, 0xf940001e | p << 5, 0xd63f03c0, 0x4ebd1fa0 | d, 0xf84107fe]
        { if any == 0 { result } else { let of = unsafe { &*(p as *const RareLanes) }; from_fn(|i| of.call(x[i], result[i])) } }
    /// The closest integer. If two are equally close, the even one.
    frintn_2d(n: D2) -> (d: D2)
        "frintn v{d}.2d, v{n}.2d" [0x4e618800 | n << 5 | d] { n.map(|n| floats::or_nan64(float(n).round_ties_even(), &[n])) }
    /// If two are equally close, the one that's further away from 0.
    frinta_4s(n: S4) -> (d: S4)
        "frinta v{d}.4s, v{n}.4s" [0x6e218800 | n << 5 | d] { n.map(|n| floats::or_nan32(f32::from_bits(n).round(), &[n])) }
    frinta_2d(n: D2) -> (d: D2) "frinta v{d}.2d, v{n}.2d" [0x6e618800 | n << 5 | d] { n.map(|n| floats::or_nan64(float(n).round(), &[n])) }
    /// Without the digits after the point.
    frintz_4s(n: S4) -> (d: S4)
        "frintz v{d}.4s, v{n}.4s" [0x4ea19800 | n << 5 | d] { n.map(|n| floats::or_nan32(f32::from_bits(n).trunc(), &[n])) }
    frintz_2d(n: D2) -> (d: D2) "frintz v{d}.2d, v{n}.2d" [0x4ee19800 | n << 5 | d] { n.map(|n| floats::or_nan64(float(n).trunc(), &[n])) }
    /// The closest integer that isn't larger.
    frintm_4s(n: S4) -> (d: S4)
        "frintm v{d}.4s, v{n}.4s" [0x4e219800 | n << 5 | d] { n.map(|n| floats::or_nan32(f32::from_bits(n).floor(), &[n])) }
    frintm_2d(n: D2) -> (d: D2) "frintm v{d}.2d, v{n}.2d" [0x4e619800 | n << 5 | d] { n.map(|n| floats::or_nan64(float(n).floor(), &[n])) }
    /// The closest integer that isn't smaller.
    frintp_4s(n: S4) -> (d: S4)
        "frintp v{d}.4s, v{n}.4s" [0x4ea18800 | n << 5 | d] { n.map(|n| floats::or_nan32(f32::from_bits(n).ceil(), &[n])) }
    frintp_2d(n: D2) -> (d: D2) "frintp v{d}.2d, v{n}.2d" [0x4ee18800 | n << 5 | d] { n.map(|n| floats::or_nan64(float(n).ceil(), &[n])) }
    /// Without their signs, also if they are NaN.
    fsqrt_4s(n: S4) -> (d: S4) "fsqrt v{d}.4s, v{n}.4s" [0x6ea1f800 | n << 5 | d] { n.map(|n| floats::or_nan32(f32::from_bits(n).sqrt(), &[n])) }
    fsqrt_2d(n: D2) -> (d: D2) "fsqrt v{d}.2d, v{n}.2d" [0x6ee1f800 | n << 5 | d] { n.map(|n| floats::or_nan64(f64::from_bits(n).sqrt(), &[n])) }
    fabs_4s(n: S4) -> (d: S4) "fabs v{d}.4s, v{n}.4s" [0x4ea0f800 | n << 5 | d] { n.map(|n| n & !(1 << 31)) }
    fabs_2d(n: D2) -> (d: D2) "fabs v{d}.2d, v{n}.2d" [0x4ee0f800 | n << 5 | d] { n.map(|n| n & !(1 << 63)) }
    /// From signed integers.
    scvtf_4s(n: S4) -> (d: S4) "scvtf v{d}.4s, v{n}.4s" [0x4e21d800 | n << 5 | d] { n.map(|n| (n as i32 as f32).to_bits()) }
    scvtf_2d(n: D2) -> (d: D2) "scvtf v{d}.2d, v{n}.2d" [0x4e61d800 | n << 5 | d] { n.map(|n| (n as i64 as f64).to_bits()) }
    /// To signed integers, without the digits after the point. What's too large becomes the closest number that fits, and NaN
    /// becomes 0.
    fcvtzs_2d(n: D2) -> (d: D2) "fcvtzs v{d}.2d, v{n}.2d" [0x4ee1b800 | n << 5 | d] { n.map(|n| float(n) as i64 as u64) }
    /// The low two lanes with 64 bits.
    fcvtl_2d(n: S4) -> (d: D2) "fcvtl v{d}.2d, v{n}.2s" [0x0e617800 | n << 5 | d] { from_fn(|i| floats::widened(n[i])) }
    fcvtl2_2d(n: S4) -> (d: D2) "fcvtl2 v{d}.2d, v{n}.4s" [0x4e617800 | n << 5 | d] { from_fn(|i| floats::widened(n[i + 2])) }
    /// Both lanes with 32 bits, in the low half of the result.
    fcvtn_2s(n: D2) -> (d: S4) "fcvtn v{d}.2s, v{n}.2d" [0x0e616800 | n << 5 | d] { [floats::narrowed(n[0]), floats::narrowed(n[1]), 0, 0] }
    /// The same, but for the high half of `a`.
    fcvtn2_4s(a: S4, n: D2) -> (d: S4 = a)
        "fcvtn2 v{d}.4s, v{n}.2d" [0x4e616800 | n << 5 | d] { [a[0], a[1], floats::narrowed(n[0]), floats::narrowed(n[1])] }

    /// Comparisons never hold for NaN. All bits of a lane are set where they do.
    fcmeq_4s(n: S4, m: S4) -> (d: S4)
        "fcmeq v{d}.4s, v{n}.4s, v{m}.4s" [0x4e20e400 | m << 16 | n << 5 | d] { from_fn(|i| mask32(f32::from_bits(n[i]) == f32::from_bits(m[i]))) }
    fcmeq_2d(n: D2, m: D2) -> (d: D2)
        "fcmeq v{d}.2d, v{n}.2d, v{m}.2d" [0x4e60e400 | m << 16 | n << 5 | d] { from_fn(|i| mask64(float(n[i]) == float(m[i]))) }
    fcmge_4s(n: S4, m: S4) -> (d: S4)
        "fcmge v{d}.4s, v{n}.4s, v{m}.4s" [0x6e20e400 | m << 16 | n << 5 | d] { from_fn(|i| mask32(f32::from_bits(n[i]) >= f32::from_bits(m[i]))) }
    fcmge_2d(n: D2, m: D2) -> (d: D2)
        "fcmge v{d}.2d, v{n}.2d, v{m}.2d" [0x6e60e400 | m << 16 | n << 5 | d] { from_fn(|i| mask64(float(n[i]) >= float(m[i]))) }
    fcmgt_4s(n: S4, m: S4) -> (d: S4)
        "fcmgt v{d}.4s, v{n}.4s, v{m}.4s" [0x6ea0e400 | m << 16 | n << 5 | d] { from_fn(|i| mask32(f32::from_bits(n[i]) > f32::from_bits(m[i]))) }
    fcmgt_2d(n: D2, m: D2) -> (d: D2)
        "fcmgt v{d}.2d, v{n}.2d, v{m}.2d" [0x6ee0e400 | m << 16 | n << 5 | d] { from_fn(|i| mask64(float(n[i]) > float(m[i]))) }
    /// Without their signs.
    facge_2d(n: D2, m: D2) -> (d: D2)
        "facge v{d}.2d, v{n}.2d, v{m}.2d" [0x6e60ec00 | m << 16 | n << 5 | d] { from_fn(|i| mask64(float(n[i]).abs() >= float(m[i]).abs())) }
    facgt_2d(n: D2, m: D2) -> (d: D2)
        "facgt v{d}.2d, v{n}.2d, v{m}.2d" [0x6ee0ec00 | m << 16 | n << 5 | d] { from_fn(|i| mask64(float(n[i]).abs() > float(m[i]).abs())) }

    // ---- Vector comparisons. All bits of a lane are set where they hold ----

    cmeq_16b(n: B16, m: B16) -> (d: B16)
        "cmeq v{d}.16b, v{n}.16b, v{m}.16b" [0x6e208c00 | m << 16 | n << 5 | d] { from_fn(|i| if n[i] == m[i] { 0xff } else { 0 }) }
    cmgt_16b(n: B16, m: B16) -> (d: B16)
        "cmgt v{d}.16b, v{n}.16b, v{m}.16b" [0x4e203400 | m << 16 | n << 5 | d] { from_fn(|i| if n[i] as i8 > m[i] as i8 { 0xff } else { 0 }) }
    /// For unsigned lanes.
    cmhi_16b(n: B16, m: B16) -> (d: B16)
        "cmhi v{d}.16b, v{n}.16b, v{m}.16b" [0x6e203400 | m << 16 | n << 5 | d] { from_fn(|i| if n[i] > m[i] { 0xff } else { 0 }) }
    /// Whether the lanes have any set bits in common.
    cmtst_16b(n: B16, m: B16) -> (d: B16)
        "cmtst v{d}.16b, v{n}.16b, v{m}.16b" [0x4e208c00 | m << 16 | n << 5 | d] { from_fn(|i| if n[i] & m[i] != 0 { 0xff } else { 0 }) }
    cmtst_8h(n: H8, m: H8) -> (d: H8)
        "cmtst v{d}.8h, v{n}.8h, v{m}.8h" [0x4e608c00 | m << 16 | n << 5 | d] { from_fn(|i| if n[i] & m[i] != 0 { u16::MAX } else { 0 }) }
    cmeq_4s(n: S4, m: S4) -> (d: S4)
        "cmeq v{d}.4s, v{n}.4s, v{m}.4s" [0x6ea08c00 | m << 16 | n << 5 | d] { from_fn(|i| mask32(n[i] == m[i])) }
    cmgt_4s(n: S4, m: S4) -> (d: S4)
        "cmgt v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea03400 | m << 16 | n << 5 | d] { from_fn(|i| mask32(n[i] as i32 > m[i] as i32)) }
    cmge_4s(n: S4, m: S4) -> (d: S4)
        "cmge v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea03c00 | m << 16 | n << 5 | d] { from_fn(|i| mask32(n[i] as i32 >= m[i] as i32)) }
    /// Whether the lanes have any set bits in common.
    cmtst_4s(n: S4, m: S4) -> (d: S4)
        "cmtst v{d}.4s, v{n}.4s, v{m}.4s" [0x4ea08c00 | m << 16 | n << 5 | d] { from_fn(|i| mask32(n[i] & m[i] != 0)) }
    cmtst_2d(n: D2, m: D2) -> (d: D2)
        "cmtst v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee08c00 | m << 16 | n << 5 | d] { from_fn(|i| mask64(n[i] & m[i] != 0)) }
    cmeq_2d(n: D2, m: D2) -> (d: D2)
        "cmeq v{d}.2d, v{n}.2d, v{m}.2d" [0x6ee08c00 | m << 16 | n << 5 | d] { from_fn(|i| mask64(n[i] == m[i])) }
    cmgt_2d(n: D2, m: D2) -> (d: D2)
        "cmgt v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee03400 | m << 16 | n << 5 | d] { from_fn(|i| mask64(n[i] as i64 > m[i] as i64)) }
    cmge_2d(n: D2, m: D2) -> (d: D2)
        "cmge v{d}.2d, v{n}.2d, v{m}.2d" [0x4ee03c00 | m << 16 | n << 5 | d] { from_fn(|i| mask64(n[i] as i64 >= m[i] as i64)) }

    /// For unsigned lanes.
    cmhs_4s(n: S4, m: S4) -> (d: S4)
        "cmhs v{d}.4s, v{n}.4s, v{m}.4s" [0x6ea03c00 | m << 16 | n << 5 | d] { from_fn(|i| mask32(n[i] >= m[i])) }
    cmhs_2d(n: D2, m: D2) -> (d: D2)
        "cmhs v{d}.2d, v{n}.2d, v{m}.2d" [0x6ee03c00 | m << 16 | n << 5 | d] { from_fn(|i| mask64(n[i] >= m[i])) }

    // ---- Bitwise. See the methods of `Builder` for versions that keep the type ----

    and_q(n: Q, m: Q) -> (d: Q) "and v{d}.16b, v{n}.16b, v{m}.16b" [0x4e201c00 | m << 16 | n << 5 | d] { n & m }
    orr_q(n: Q, m: Q) -> (d: Q) "orr v{d}.16b, v{n}.16b, v{m}.16b" [0x4ea01c00 | m << 16 | n << 5 | d] { n | m }
    eor_q(n: Q, m: Q) -> (d: Q) "eor v{d}.16b, v{n}.16b, v{m}.16b" [0x6e201c00 | m << 16 | n << 5 | d] { n ^ m }
    /// `n & !m`
    bic_q(n: Q, m: Q) -> (d: Q) "bic v{d}.16b, v{n}.16b, v{m}.16b" [0x4e601c00 | m << 16 | n << 5 | d] { n & !m }
    not_q(n: Q) -> (d: Q) "mvn v{d}.16b, v{n}.16b" [0x6e205800 | n << 5 | d] { !n }
    /// Takes the bits of `yes` where `mask` is set, and those of `no` elsewhere.
    bsl_q(mask: Q, yes: Q, no: Q) -> (d: Q = mask)
        "bsl v{d}.16b, v{yes}.16b, v{no}.16b" [0x6e601c00 | no << 16 | yes << 5 | d] { mask & yes | !mask & no }
    /// The same, but overwrites `no`.
    bit_q(no: Q, yes: Q, mask: Q) -> (d: Q = no)
        "bit v{d}.16b, v{yes}.16b, v{mask}.16b" [0x6ea01c00 | mask << 16 | yes << 5 | d] { mask & yes | !mask & no }

    // ---- Polynomials ----

    /// A product without carries. If all bits of `m` are set, each of the low 64 bits is the sum, without carries, of all bits of
    /// `n` up to that one.
    pmull_1q(n: D, m: D) -> (d: Q) "pmull v{d}.1q, v{n}.1d, v{m}.1d" [0x0ee0e000 | m << 16 | n << 5 | d]
        { (0..64).filter(|i| m >> i & 1 == 1).fold(0, |all, i| all ^ (n as u128) << i) }

    // ---- Hashing ----

    /// A round of AES on `a ^ m`. Each bit of the input can change 32 bits of the result, and after two of them all 128.
    aes_16b(a: B16, m: B16) -> (d: B16 = a)
        "aese v{d}.16b, v{m}.16b\naesmc v{d}.16b, v{d}.16b" [0x4e284800 | m << 5 | d, 0x4e286800 | d << 5 | d] { aes_round(a, m) }

    /// Four rounds of SHA-256. `abcd` and `efgh` are its state, and `words` has the next words of the block with their constants added. This gives the new `abcd`.
    sha256h(abcd: S4, efgh: S4, words: S4) -> (d: S4 = abcd)
        "sha256h q{d}, q{efgh}, v{words}.4s" [0x5e004000 | words << 16 | efgh << 5 | d] { sha256_rounds(abcd, efgh, words).0 }
    /// The same rounds, but this gives the new `efgh`.
    sha256h2(efgh: S4, abcd: S4, words: S4) -> (d: S4 = efgh)
        "sha256h2 q{d}, q{abcd}, v{words}.4s" [0x5e005000 | words << 16 | abcd << 5 | d] { sha256_rounds(abcd, efgh, words).1 }
    /// What two rounds of SHA-512 add to the state, with the one of the first round in the high half. `sums` has the last two numbers of the state before, `h` and `g`, each with the
    /// constant and the word of its round added.
    sha512h(sums: D2, fg: D2, de: D2) -> (d: D2 = sums)
        "sha512h q{d}, q{fg}, v{de}.2d" [0xce608000 | de << 16 | fg << 5 | d]
        {
            let ([f, g], [d, e]) = (fg, de);
            let first = sums[1].wrapping_add(turned(e, [14, 18, 41])).wrapping_add(e & f ^ !e & g);
            let next = d.wrapping_add(first);
            [sums[0].wrapping_add(turned(next, [14, 18, 41])).wrapping_add(next & e ^ !next & f), first]
        }
    /// The new `a` and `b`, given that.
    sha512h2(added: D2, cd: D2, ab: D2) -> (d: D2 = added)
        "sha512h2 q{d}, q{cd}, v{ab}.2d" [0xce608400 | ab << 16 | cd << 5 | d]
        {
            let ([c, _], [a, b]) = (cd, ab);
            let first = added[1].wrapping_add(turned(a, [28, 34, 39])).wrapping_add(a & b ^ a & c ^ b & c);
            [added[0].wrapping_add(turned(first, [28, 34, 39])).wrapping_add(first & a ^ first & b ^ a & b), first]
        }
    /// The first half of calculating two more words from the 16 before them, of which this takes the first 4.
    sha512su0(a: D2, b: D2) -> (d: D2 = a)
        "sha512su0 v{d}.2d, v{b}.2d" [0xcec08000 | b << 5 | d]
        { [a[0].wrapping_add(sha512_mixed(a[1], [1, 8], 7)), a[1].wrapping_add(sha512_mixed(b[0], [1, 8], 7))] }
    /// The second half, with the last 2, and the 2 that come 7 before the new ones.
    sha512su1(a: D2, last: D2, middle: D2) -> (d: D2 = a)
        "sha512su1 v{d}.2d, v{last}.2d, v{middle}.2d" [0xce608800 | middle << 16 | last << 5 | d]
        { from_fn(|i| a[i].wrapping_add(sha512_mixed(last[i], [19, 61], 6)).wrapping_add(middle[i])) }

    /// The first half of calculating four more words from the 16 before them, of which this takes the first 8.
    sha256su0(a: S4, b: S4) -> (d: S4 = a)
        "sha256su0 v{d}.4s, v{b}.4s" [0x5e282800 | b << 5 | d]
        { from_fn(|i| a[i].wrapping_add(sha256_mixed(*a.iter().chain(&b).nth(i + 1).unwrap(), [7, 18], 3))) }
    /// The second half, with the last 8.
    sha256su1(a: S4, c: S4, last: S4) -> (d: S4 = a)
        "sha256su1 v{d}.4s, v{c}.4s, v{last}.4s" [0x5e006000 | last << 16 | c << 5 | d]
        {
            let mut words: Vec<u32> = c.into_iter().chain(last).collect();
            (0..4).for_each(|i| words.push(a[i].wrapping_add(words[i + 1]).wrapping_add(sha256_mixed(words[i + 6], [17, 19], 10))));
            from_fn(|i| words[8 + i])
        }

    // ---- Rearranging lanes ----

    /// The even lanes of `n`, then those of `m`.
    uzp1_4s(n: S4, m: S4) -> (d: S4) "uzp1 v{d}.4s, v{n}.4s, v{m}.4s" [0x4e801800 | m << 16 | n << 5 | d] { [n[0], n[2], m[0], m[2]] }
    /// The odd lanes of `n`, then those of `m`.
    uzp2_4s(n: S4, m: S4) -> (d: S4) "uzp2 v{d}.4s, v{n}.4s, v{m}.4s" [0x4e805800 | m << 16 | n << 5 | d] { [n[1], n[3], m[1], m[3]] }
    uzp1_8h(n: H8, m: H8) -> (d: H8)
        "uzp1 v{d}.8h, v{n}.8h, v{m}.8h" [0x4e401800 | m << 16 | n << 5 | d] { from_fn(|i| if i < 4 { n[2 * i] } else { m[2 * i - 8] }) }
    /// The even lanes of `n`, then those of `m`.
    uzp1_16b(n: B16, m: B16) -> (d: B16)
        "uzp1 v{d}.16b, v{n}.16b, v{m}.16b" [0x4e001800 | m << 16 | n << 5 | d] { from_fn(|i| if i < 8 { n[2 * i] } else { m[2 * i - 16] }) }
    /// The odd lanes of `n`, then those of `m`.
    uzp2_16b(n: B16, m: B16) -> (d: B16)
        "uzp2 v{d}.16b, v{n}.16b, v{m}.16b" [0x4e005800 | m << 16 | n << 5 | d] { from_fn(|i| if i < 8 { n[2 * i + 1] } else { m[2 * i - 15] }) }
    /// The low lanes of both.
    uzp1_2d(n: D2, m: D2) -> (d: D2) "uzp1 v{d}.2d, v{n}.2d, v{m}.2d" [0x4ec01800 | m << 16 | n << 5 | d] { [n[0], m[0]] }
    /// The high lanes of both.
    uzp2_2d(n: D2, m: D2) -> (d: D2) "uzp2 v{d}.2d, v{n}.2d, v{m}.2d" [0x4ec05800 | m << 16 | n << 5 | d] { [n[1], m[1]] }
    /// The low lanes of both, taking turns.
    zip1_16b(n: B16, m: B16) -> (d: B16)
        "zip1 v{d}.16b, v{n}.16b, v{m}.16b" [0x4e003800 | m << 16 | n << 5 | d] { from_fn(|i| if i % 2 == 0 { n[i / 2] } else { m[i / 2] }) }
    /// The high lanes of both, taking turns.
    zip2_16b(n: B16, m: B16) -> (d: B16)
        "zip2 v{d}.16b, v{n}.16b, v{m}.16b" [0x4e007800 | m << 16 | n << 5 | d] { from_fn(|i| if i % 2 == 0 { n[8 + i / 2] } else { m[8 + i / 2] }) }
    zip1_8h(n: H8, m: H8) -> (d: H8)
        "zip1 v{d}.8h, v{n}.8h, v{m}.8h" [0x4e403800 | m << 16 | n << 5 | d] { from_fn(|i| if i % 2 == 0 { n[i / 2] } else { m[i / 2] }) }
    zip2_8h(n: H8, m: H8) -> (d: H8)
        "zip2 v{d}.8h, v{n}.8h, v{m}.8h" [0x4e407800 | m << 16 | n << 5 | d] { from_fn(|i| if i % 2 == 0 { n[4 + i / 2] } else { m[4 + i / 2] }) }
    zip1_4s(n: S4, m: S4) -> (d: S4) "zip1 v{d}.4s, v{n}.4s, v{m}.4s" [0x4e803800 | m << 16 | n << 5 | d] { [n[0], m[0], n[1], m[1]] }
    zip2_4s(n: S4, m: S4) -> (d: S4) "zip2 v{d}.4s, v{n}.4s, v{m}.4s" [0x4e807800 | m << 16 | n << 5 | d] { [n[2], m[2], n[3], m[3]] }
    zip1_2d(n: D2, m: D2) -> (d: D2) "zip1 v{d}.2d, v{n}.2d, v{m}.2d" [0x4ec03800 | m << 16 | n << 5 | d] { [n[0], m[0]] }
    zip2_2d(n: D2, m: D2) -> (d: D2) "zip2 v{d}.2d, v{n}.2d, v{m}.2d" [0x4ec07800 | m << 16 | n << 5 | d] { [n[1], m[1]] }
    /// The even lanes of both, taking turns.
    trn1_4s(n: S4, m: S4) -> (d: S4) "trn1 v{d}.4s, v{n}.4s, v{m}.4s" [0x4e802800 | m << 16 | n << 5 | d] { [n[0], m[0], n[2], m[2]] }
    /// The low half of the lanes, with their sign extended.
    sxtl_8h(n: B16) -> (d: H8) "sxtl v{d}.8h, v{n}.8b" [0x0f08a400 | n << 5 | d] { from_fn(|i| n[i] as i8 as u16) }
    sxtl_4s(n: H8) -> (d: S4) "sxtl v{d}.4s, v{n}.4h" [0x0f10a400 | n << 5 | d] { from_fn(|i| n[i] as i16 as u32) }
    /// The high half of the lanes, with their sign extended.
    sxtl2_8h(n: B16) -> (d: H8) "sxtl2 v{d}.8h, v{n}.16b" [0x4f08a400 | n << 5 | d] { from_fn(|i| n[i + 8] as i8 as u16) }
    sxtl2_4s(n: H8) -> (d: S4) "sxtl2 v{d}.4s, v{n}.8h" [0x4f10a400 | n << 5 | d] { from_fn(|i| n[i + 4] as i16 as u32) }
    uxtl_8h(n: B16) -> (d: H8) "uxtl v{d}.8h, v{n}.8b" [0x2f08a400 | n << 5 | d] { from_fn(|i| n[i] as u16) }
    uxtl_4s(n: H8) -> (d: S4) "uxtl v{d}.4s, v{n}.4h" [0x2f10a400 | n << 5 | d] { from_fn(|i| n[i] as u32) }
    uxtl2_8h(n: B16) -> (d: H8) "uxtl2 v{d}.8h, v{n}.16b" [0x6f08a400 | n << 5 | d] { from_fn(|i| n[i + 8] as u16) }
    uxtl2_4s(n: H8) -> (d: S4) "uxtl2 v{d}.4s, v{n}.8h" [0x6f10a400 | n << 5 | d] { from_fn(|i| n[i + 4] as u32) }
    /// The low two lanes, with their sign extended.
    sxtl_2d(n: S4) -> (d: D2) "sxtl v{d}.2d, v{n}.2s" [0x0f20a400 | n << 5 | d] { from_fn(|i| n[i] as i32 as u64) }
    /// The high two lanes, with their sign extended.
    sxtl2_2d(n: S4) -> (d: D2) "sxtl2 v{d}.2d, v{n}.4s" [0x4f20a400 | n << 5 | d] { from_fn(|i| n[i + 2] as i32 as u64) }
    uxtl_2d(n: S4) -> (d: D2) "uxtl v{d}.2d, v{n}.2s" [0x2f20a400 | n << 5 | d] { from_fn(|i| n[i] as u64) }
    uxtl2_2d(n: S4) -> (d: D2) "uxtl2 v{d}.2d, v{n}.4s" [0x6f20a400 | n << 5 | d] { from_fn(|i| n[i + 2] as u64) }
    /// 16 bytes from the middle of `n` followed by `m`, starting at byte `at`.
    ext_16b(n: B16, m: B16, at: Lane<15>) -> (d: B16)
        "ext v{d}.16b, v{n}.16b, v{m}.16b, #{at}" [0x6e000000 | m << 16 | at << 11 | n << 5 | d]
        { from_fn(|i| *n.iter().chain(&m).nth(at as usize + i).unwrap()) }
    /// Picks bytes of `n` by number. Numbers above 15 give 0.
    tbl_16b(n: B16, at: B16) -> (d: B16)
        "tbl v{d}.16b, {{v{n}.16b}}, v{at}.16b" [0x4e000000 | at << 16 | n << 5 | d] { at.map(|at| *n.get(at as usize).unwrap_or(&0)) }
    /// Like `tbl_16b`, but numbers above 15 leave the byte as it is in `a`.
    tbx_16b(a: B16, n: B16, at: B16) -> (d: B16 = a)
        "tbx v{d}.16b, {{v{n}.16b}}, v{at}.16b" [0x4e001000 | at << 16 | n << 5 | d]
        { from_fn(|i| *n.get(at[i] as usize).unwrap_or(&a[i])) }
    /// Picks bytes by number from `n` followed by `m`, twice. Numbers above 31 give 0.
    ///
    /// The table has to be in two registers in a row, so it's moved to [`SCRATCH`]. So is
    /// the first result, because `d` can be the same register as `bt`.
    tbl_32b_twice(n: B16, m: B16, at: B16, bt: B16) -> (d: B16, e: B16)
        "mov v30.16b, v{n}.16b\nmov v31.16b, v{m}.16b\ntbl v29.16b, {{v30.16b, v31.16b}}, v{at}.16b\ntbl v{e}.16b, {{v30.16b, v31.16b}}, v{bt}.16b\nmov v{d}.16b, v29.16b"
        [0x4ea01c00 | n << 16 | n << 5 | 30, 0x4ea01c00 | m << 16 | m << 5 | 31,
         0x4e002000 | at << 16 | 30 << 5 | 29, 0x4e002000 | bt << 16 | 30 << 5 | e, 0x4ebd1fa0 | d]
        { let pick = |at: [u8; 16]| at.map(|at| *n.iter().chain(&m).nth(at as usize).unwrap_or(&0)); (pick(at), pick(bt)) }
    /// Picks bytes by number from 64 bytes in memory. Numbers above 63 give 0.
    ///
    /// The table has to be in four registers in a row, so it's loaded into [`SCRATCH`].
    tbl_64b(p: P, at: B16) -> (d: B16)
        "ld1 {{v28.16b, v29.16b, v30.16b, v31.16b}}, [x{p}]\ntbl v{d}.16b, {{v28.16b, v29.16b, v30.16b, v31.16b}}, v{at}.16b"
        [0x4c402000 | p << 5 | 28, 0x4e006000 | at << 16 | 28 << 5 | d]
        { let table: [u8; 64] = cpu.load(p); at.map(|at| *table.get(at as usize).unwrap_or(&0)) }

    // ---- For the allocator: constants after the code, and the stack frame ----

    ldr_x_literal(from: Literal) -> (t: X) "ldr x{t}, {from}" [0x58000000 | near(from) | t] { cpu.literal(from) as u64 }
    ldr_q_literal(from: Literal) -> (t: Q) "ldr q{t}, {from}" [0x9c000000 | near(from) | t] { cpu.literal(from) }
    ldr_x_slot(from: Slot) -> (t: X) "ldr x{t}, [sp, #{from}]" [0xf94003e0 | from << 10 | t] { cpu.stack(from) as u64 }
    str_x_slot(t: X, to: Slot) -> () "str x{t}, [sp, #{to}]" [0xf90003e0 | to << 10 | t] { cpu.set_stack(to, t as u128) }
    ldr_q_slot(from: Slot) -> (t: Q) "ldr q{t}, [sp, #{from}]" [0x3dc003e0 | (from / 2) << 10 | t] { cpu.stack(from) }
    str_q_slot(t: Q, to: Slot) -> () "str q{t}, [sp, #{to}]" [0x3d8003e0 | (to / 2) << 10 | t] { cpu.set_stack(to, t) }
    /// Makes room for all slots before this one, which has an even number.
    enter(end: Slot) -> ()
        "sub sp, sp, #{end} / 4096, lsl #12\nsub sp, sp, #{end} % 4096"
        [0xd14003ff | (end >> 9) << 10, 0xd10003ff | (end % 512 * 8) << 10] { }
    leave(end: Slot) -> ()
        "add sp, sp, #{end} / 4096, lsl #12\nadd sp, sp, #{end} % 4096"
        [0x914003ff | (end >> 9) << 10, 0x910003ff | (end % 512 * 8) << 10] { }
}
