//! Counts about how many different values there are, for `approx_count_distinct` over many rows without groups.
//!
//! As long as there are few of them, their hashes are kept in a small hash table, and the count is exact, unless two values have the same hash. After that, it's
//! a [HyperLogLog](https://algo.inria.fr/flajolet/Publications/FlFuGaMe07.pdf): the first bits of a hash choose one of many registers, which keeps the largest number
//! of zeros that came next in any hash. A long row of zeros is rare, so it takes many different values until one comes.
//!
//! ```text
//! hash = 0010 0001 1011 ...    register 2 has seen 3 zeros and a one, so it's at least 4
//! ```
//!
//! Registers have seen all values, also those in the hash table. So it only depends on the values which way is used in the end, and not on how threads share the rows.

use backend::{BitRange, Builder, Cond, P, Val, X};
use std::mem::offset_of;

/// Up to this many different values, the count is exact.
pub const EXACT: usize = 1 << 12;
const SLOT_BITS: usize = 13;
/// With this many registers, the standard error is 0.81%, which is [1.04 divided by the root of their number](https://algo.inria.fr/flajolet/Publications/FlFuGaMe07.pdf).
const REGISTER_BITS: usize = 14;
/// All bits after those that choose the register.
const REST: usize = 64 - REGISTER_BITS;

/// All of it is zero at the start.
#[repr(C)]
pub struct Sketch {
    /// How many hashes there are in the table. Once it's more than [`EXACT`], nothing is added there anymore.
    count: u64,
    /// The hashes, starting with the slot that their first bits say. 0 is an empty one.
    slots: [u64; 1 << SLOT_BITS],
    registers: [u8; 1 << REGISTER_BITS],
}

const MULTIPLIERS: [u64; 2] = [0x9e37_79b9_7f4a_7c15, 0xd6e8_feb8_6659_fd93];

/// The hashes of values have 32 bits, and similar values can have similar ones. Here, all bits have to be random. That can't make different ones the same.
fn mixed(hash: u32) -> u64 {
    let mixed = (hash as u64).wrapping_mul(MULTIPLIERS[0]);
    (mixed ^ mixed >> 32).wrapping_mul(MULTIPLIERS[1])
}

/// The same as [`Sketch::add`], for code that goes through many hashes.
pub fn emit_add(f: &mut Builder, sketch: Val<P>, hash: Val<X>) {
    let sketch = f.variable(sketch);
    let [first, second] = MULTIPLIERS.map(|multiplier| f.constant::<X>(multiplier));
    let product = f.mul_x(hash, first);
    let high = f.lsr_x(product, 32);
    let mixed = f.eor_x(product, high);
    let mixed = f.mul_x(mixed, second);
    let mixed = f.variable(mixed);
    let (registers, done) = (f.label(), f.label());

    let count = f.ldr_x(sketch, offset_of!(Sketch, count));
    let count = f.variable(count);
    let most = f.constant::<X>(EXACT as u64);
    f.branch_x(count, Cond::Above, most, registers);
    let one = f.constant::<X>(1);
    let stored = f.orr_x(mixed, one);
    let stored = f.variable(stored);
    let slots = f.add_p_imm(sketch, offset_of!(Sketch, slots));
    let slots = f.variable(slots);
    let slot = f.lsr_x(mixed, 64 - SLOT_BITS);
    let slot = f.variable(slot);
    let (next, is_new) = (f.place_here(), f.label());
    let other = f.ldr_x_at(slots, slot);
    let other = f.variable(other);
    f.branch_x(other, Cond::Eq, stored, done);
    f.branch_zero(other, is_new);
    let after = f.add_x_imm(slot, 1);
    let after = f.ubfx_x(after, BitRange { start: 0, len: SLOT_BITS as u32 });
    f.set(slot, after);
    f.jump(next);
    f.place(is_new);
    f.str_x_at(stored.fixed(), slots, slot);
    let more = f.add_x_imm(count, 1);
    f.str_x(more, sketch, offset_of!(Sketch, count));

    f.place(registers);
    let (number, first) = (f.lsr_x(mixed, REST), f.constant::<X>(offset_of!(Sketch, registers) as u64));
    let register = f.add_x(number, first);
    let register = f.add_p(sketch, register);
    let (rest, last) = (f.lsl_x(mixed, REGISTER_BITS), f.constant::<X>(1 << (REGISTER_BITS - 1)));
    let rest = f.orr_x(rest, last);
    let zeros = f.leading_zeros_x(rest);
    let rank = f.add_x_imm(zeros, 1);
    let before = f.ldrb(register, 0);
    f.branch_x(rank, Cond::BelowEq, before, done);
    f.strb(rank, register, 0);
    f.place(done);
}

impl Sketch {
    /// How many numbers of 64 bits it needs.
    pub const SIZE: usize = size_of::<Sketch>() / 8;

    pub fn new() -> Box<Sketch> {
        // All zeros are fine, and this never puts it on the stack.
        unsafe { Box::new_zeroed().assume_init() }
    }

    /// A simple version of what generated code does with the hash of a value.
    pub fn add(&mut self, hash: u32) {
        let mixed = mixed(hash);
        if self.count as usize <= EXACT && !self.insert(mixed | 1) {
            return;
        }
        let rank = (mixed << REGISTER_BITS | 1 << (REGISTER_BITS - 1)).leading_zeros() as u8 + 1;
        let register = &mut self.registers[(mixed >> REST) as usize];
        *register = rank.max(*register);
    }

    /// Whether it wasn't in the table before.
    fn insert(&mut self, stored: u64) -> bool {
        let mut slot = (stored >> (64 - SLOT_BITS)) as usize;
        while self.slots[slot] != 0 {
            if self.slots[slot] == stored {
                return false;
            }
            slot = (slot + 1) % self.slots.len();
        }
        self.slots[slot] = stored;
        self.count += 1;
        true
    }

    /// Takes over the values of another one.
    pub fn merge(&mut self, other: &Sketch) {
        for stored in other.slots.iter().filter(|stored| **stored != 0) {
            if self.count as usize <= EXACT {
                self.insert(*stored);
            }
        }
        // The other one can have more than it knows.
        self.count = self.count.max(if other.count as usize > EXACT { other.count } else { 0 });
        self.registers.iter_mut().zip(&other.registers).for_each(|(own, other)| *own = *other.max(own));
    }

    /// About how many different values there were.
    pub fn estimate(&self) -> u64 {
        if self.count as usize <= EXACT {
            return self.count;
        }
        // Different values can have the same hash. This is how many it usually takes for that many different ones.
        const HASHES: f64 = (1u64 << 32) as f64;
        let hashes = self.hashes().min(HASHES * 0.999);
        (-HASHES * (-hashes / HASHES).ln_1p()).round() as u64
    }

    /// About how many different hashes there were. That's the estimator of [Ertl](https://arxiv.org/abs/1702.01284) (2017), which also has no bias for few or
    /// very many of them.
    fn hashes(&self) -> f64 {
        let registers = self.registers.len() as f64;
        let mut counts = [0.0; REST + 2];
        self.registers.iter().for_each(|rank| counts[*rank as usize] += 1.0);
        let mut sum = registers * tau(1.0 - counts[REST + 1] / registers);
        for count in counts[1..=REST].iter().rev() {
            sum = (sum + count) / 2.0;
        }
        sum += registers * sigma(counts[0] / registers);
        registers * registers / (2.0 * std::f64::consts::LN_2 * sum)
    }
}

/// For registers that are still 0.
fn sigma(part: f64) -> f64 {
    if part == 1.0 {
        return f64::INFINITY;
    }
    let (mut power, mut factor, mut sum) = (part, 1.0, part);
    loop {
        power *= power;
        let before = sum;
        sum += power * factor;
        factor *= 2.0;
        if sum == before {
            return sum;
        }
    }
}

/// For those that can't get any larger.
fn tau(part: f64) -> f64 {
    if part == 0.0 || part == 1.0 {
        return 0.0;
    }
    let (mut root, mut factor, mut sum) = (part, 1.0, 1.0 - part);
    loop {
        root = root.sqrt();
        factor /= 2.0;
        let before = sum;
        sum -= (1.0 - root).powi(2) * factor;
        if sum == before {
            return sum / 3.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hashes as for the numbers 0, 1, 2, ...
    fn of(values: std::ops::Range<u64>) -> Box<Sketch> {
        let mut sketch = Sketch::new();
        values.for_each(|value| sketch.add(crate::hash::hash(0, [value as u32, (value >> 32) as u32])));
        sketch
    }

    #[test]
    fn few_values_are_exact() {
        for count in [0, 1, 2, 100, 4000, EXACT as u64] {
            assert_eq!(of(0..count).estimate(), count);
            // Also if several threads have some of them, and several of these the same.
            let mut merged = of(0..count / 2);
            merged.merge(&of(count / 3..count));
            assert_eq!(merged.estimate(), count);
        }
    }

    #[test]
    fn estimates_are_close() {
        let mut errors = vec![];
        for round in 0..20 {
            for count in [EXACT as u64 + 1, 10_000, 40_000, 100_000, 1_000_000] {
                let first = round * 1_000_000_007;
                let whole = of(first..first + count);
                errors.push(whole.estimate() as f64 / count as f64 - 1.0);
                // It makes no difference how the values are spread.
                if count < 100_000 {
                    let mut merged = of(first..first + count / 2);
                    merged.merge(&of(first + count / 3..first + count));
                    merged.merge(&of(first..first + 10));
                    assert_eq!(merged.estimate(), whole.estimate());
                    let mut turned = of(first..first + 10);
                    turned.merge(&whole);
                    assert_eq!(turned.estimate(), whole.estimate());
                }
            }
        }
        let average = errors.iter().sum::<f64>() / errors.len() as f64;
        let deviation = (errors.iter().map(|error| error * error).sum::<f64>() / errors.len() as f64).sqrt();
        assert!(average.abs() < 0.003 && deviation < 0.01, "{average} on average, usually {deviation}");
    }
}
