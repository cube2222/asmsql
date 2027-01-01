//! Finite state entropy, as [zstd](https://www.rfc-editor.org/rfc/rfc8878#section-4.1) has it: like Huffman codes, but a symbol can also take a fraction of a bit.
//!
//! There's a table with a power of two of states, and each symbol has as many of them as fit how often it comes. The state after a symbol is one of its own, and which one
//! says a part of what the next one is. A decoder goes from the first symbol to the last one, so this goes the other way.

use super::bits::BitWriter;

/// How likely each symbol is, as a number of states.
#[derive(Clone, Debug, PartialEq)]
pub struct Distribution {
    /// There are two to the power of this many states.
    pub log: u32,
    /// They add up to that. -1 is for symbols that are rarer than one state, which still get one.
    pub states: Vec<i16>,
}

impl Distribution {
    /// For these counts, of which at least two aren't 0. The log is at most `most`, and smaller if there are few symbols.
    pub fn of(counts: &[u32], most: u32) -> Distribution {
        let total: u64 = counts.iter().map(|count| *count as u64).sum();
        let different = counts.iter().filter(|count| **count > 0).count();
        // Every symbol needs a state, and more of them only pay off for many symbols.
        let least = usize::BITS - different.leading_zeros();
        let log = (u64::BITS - total.leading_zeros()).saturating_sub(2).min(most).max(least).max(5);
        let size = 1i64 << log;
        let share = |count: u32| (count as u64 * size as u64 / total) as i64;
        let mut states: Vec<i16> = counts.iter().map(|count| if *count == 0 { 0 } else { share(*count).max(1) as i16 }).collect();
        let mut left = size - states.iter().map(|states| *states as i64).sum::<i64>();
        // Whoever gets one more or less should notice it the least.
        while left != 0 {
            let step = left.signum() as i16;
            let cost = |symbol: usize| {
                let (count, now) = (counts[symbol] as f64, states[symbol] as f64);
                count * (now / (now + step as f64)).log2()
            };
            let can_change = |symbol: &usize| counts[*symbol] > 0 && states[*symbol] + step >= 1;
            let best = (0..counts.len()).filter(can_change).min_by(|a, b| cost(*a).total_cmp(&cost(*b))).expect("there are more states than symbols");
            states[best] += step;
            left -= step as i64;
        }
        states.truncate(states.iter().rposition(|states| *states != 0).expect("there's a symbol") + 1);
        Distribution { log, states }
    }

    /// About how many bits symbols with these counts take. `None` if one of them can't be written.
    pub fn cost(&self, counts: &[u32]) -> Option<f64> {
        let of_symbol = |(symbol, count): (usize, &u32)| match self.states.get(symbol) {
            _ if *count == 0 => Some(0.0),
            None | Some(0) => None,
            Some(states) => Some(*count as f64 * (self.log as f64 - (states.unsigned_abs() as f64).log2())),
        };
        counts.iter().enumerate().map(of_symbol).sum()
    }

    /// How a decoder gets to know it.
    pub fn description(&self) -> Vec<u8> {
        let mut out = BitWriter::default();
        out.add(self.log as u64 - 5, 4);
        let mut left = (1i32 << self.log) + 1;
        let (mut threshold, mut bits) = (1i32 << self.log, self.log + 1);
        let mut symbol = 0;
        while left > 1 {
            let states = self.states[symbol] as i32;
            symbol += 1;
            // Numbers that can't be that large take one bit less.
            let most = 2 * threshold - 1 - left;
            left -= states.abs();
            let mut number = states + 1;
            if number >= threshold {
                number += most;
            }
            out.add(number as u64, bits - (number < most) as u32);
            out.flush();
            while left < threshold && left > 1 {
                threshold >>= 1;
                bits -= 1;
            }
            // After a 0, it says how many more there are, in steps of 3.
            if states == 0 {
                let mut more = self.states[symbol..].iter().take_while(|states| **states == 0).count();
                symbol += more;
                while more >= 3 {
                    out.add(3, 2);
                    out.flush();
                    more -= 3;
                }
                out.add(more as u64, 2);
                out.flush();
            }
        }
        out.align();
        out.bytes
    }
}

/// How a symbol changes the state.
#[derive(Clone, Copy, Debug, Default)]
struct Change {
    /// With the current state, the number of bits is in the highest 16.
    bits: u32,
    /// Where its own states start, less how many there are.
    start: i32,
}

/// Writes symbols of one kind.
pub struct Encoder {
    log: u32,
    /// The next state, by symbol.
    next: Vec<u16>,
    changes: Vec<Change>,
}

impl Encoder {
    pub fn new(Distribution { log, states }: &Distribution) -> Encoder {
        let size = 1usize << log;
        // Which symbol each state is for. They are spread evenly, and the rarest ones come last.
        let mut symbols = vec![0; size];
        let mut end = size;
        for (symbol, _) in states.iter().enumerate().filter(|(_, states)| **states == -1) {
            end -= 1;
            symbols[end] = symbol;
        }
        let (step, mut at) = ((size >> 1) + (size >> 3) + 3, 0);
        for (symbol, count) in states.iter().enumerate() {
            for _ in 0..*count {
                symbols[at] = symbol;
                at = (at + step) & (size - 1);
                while at >= end {
                    at = (at + step) & (size - 1);
                }
            }
        }
        let mut changes = vec![];
        let mut starts = vec![];
        let mut total = 0;
        for states in states {
            starts.push(total as usize);
            let count = states.unsigned_abs() as u32;
            changes.push(match count {
                0 => Change::default(),
                1 => Change { bits: (log << 16) - (1 << log), start: total - 1 },
                _ => {
                    let most = log - (count - 1).ilog2();
                    Change { bits: (most << 16) - (count << most), start: total - count as i32 }
                }
            });
            total += count as i32;
        }
        let mut next = vec![0; size];
        for (state, symbol) in symbols.iter().enumerate() {
            next[starts[*symbol]] = (size + state) as u16;
            starts[*symbol] += 1;
        }
        Encoder { log: *log, next, changes }
    }

    /// For a kind of which all symbols are the same. They take no bits.
    pub fn of_one() -> Encoder {
        Encoder { log: 0, next: vec![1; 2], changes: vec![Change { bits: 0, start: 0 }; 256] }
    }

    /// The state after the last symbol.
    #[inline(always)]
    pub fn start(&self, symbol: u8) -> u32 {
        let Change { bits, start } = self.changes[symbol as usize];
        let count = (bits + (1 << 15)) >> 16;
        self.next[((((count << 16) - bits) >> count) as i32 + start) as usize] as u32
    }

    /// Writes the symbol before the ones so far.
    #[inline(always)]
    pub fn add(&self, state: &mut u32, symbol: u8, out: &mut BitWriter) {
        let Change { bits, start } = self.changes[symbol as usize];
        let count = (*state + bits) >> 16;
        out.add((*state & ((1 << count) - 1)) as u64, count);
        *state = self.next[((*state >> count) as i32 + start) as usize] as u32;
    }

    /// Writes the state at last, which is where a decoder starts.
    #[inline(always)]
    pub fn finish(&self, state: u32, out: &mut BitWriter) {
        out.add((state & ((1 << self.log) - 1)) as u64, self.log);
    }
}
