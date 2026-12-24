//! Tests with random instructions and programs.

mod encoder;
mod floats;
mod programs;

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
        z ^ z >> 31
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    /// Mostly numbers where something could go wrong.
    fn number(&mut self) -> u64 {
        match self.below(6) {
            0 => 0,
            1 => self.below(70) as u64,
            2 => (self.below(70) as u64).wrapping_neg(),
            3 => 1 << self.below(64),
            4 => self.next() as i32 as u64,
            _ => self.next(),
        }
    }

    /// A float with 32 bits, or 64 if it's `wide`. Often one that has rules of its own.
    fn float(&mut self, wide: bool) -> u64 {
        let special = [0.0, -0.0, 1.0, 2.5, -2.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN, f64::MAX, f64::MIN_POSITIVE, 1e30, -1e-30, 9.3e18];
        let float = match self.below(3) {
            0 => self.pick(&special),
            1 => self.below(1000) as f64 / 8.0 - 50.0,
            _ => f64::from_bits(self.next()),
        };
        // The last bit makes a NaN one that asks for an exception, if nothing else is set.
        let signaling = float.is_nan() && self.chance(50);
        match (wide, signaling) {
            (true, false) => float.to_bits(),
            (true, true) => 0x7ff0 << 48 | 1 + self.below(3) as u64,
            (false, false) => (float as f32).to_bits() as u64,
            (false, true) => 0xff80 << 16 | 1 + self.below(3) as u64,
        }
    }

    fn vector(&mut self) -> u128 {
        match self.below(5) {
            3 => (0..2).fold(0, |v, _| v << 64 | self.float(true) as u128),
            4 => (0..4).fold(0, |v, _| v << 32 | self.float(false) as u128),
            0 => (self.number() as u128) << 64 | self.number() as u128,
            1 => u128::from_le_bytes([self.next() as u8; 16]),
            _ => (0..4).fold(0, |v, _| v << 32 | self.number() as u32 as u128),
        }
    }
}
