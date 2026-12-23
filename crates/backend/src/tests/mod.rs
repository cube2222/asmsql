//! Tests with random instructions and programs.

mod encoder;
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

    fn vector(&mut self) -> u128 {
        match self.below(3) {
            0 => (self.number() as u128) << 64 | self.number() as u128,
            1 => u128::from_le_bytes([self.next() as u8; 16]),
            _ => (0..4).fold(0, |v, _| v << 32 | self.number() as u32 as u128),
        }
    }
}
