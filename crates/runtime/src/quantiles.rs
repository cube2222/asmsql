//! Quantiles of a random sample, for `approx_quantile` over many rows without groups.
//!
//! At first, a thread keeps all values. Once there are too many, it throws away half of them, whichever it happens to be, and from then on only takes half of the rows. The next time,
//! it's a quarter, and so on. So any value is among them with the same chance, and once most rows are skipped, it hardly takes any time:
//!
//! ```text
//! 1, 2, 3, ... 20,000    →    2, 3, 7, ...    then one row in 2 on average    →    7, 12, ...    then one in 4
//! ```
//!
//! With 64K values, the one that's found for the median is one of those from 49.4% to 50.6% in 99.7% of all cases. That has nothing to do with how many rows there are.

use compiler::Rank;

/// How many values all threads keep together, more or less.
const ENOUGH: usize = 1 << 17;
/// A thread keeps at least this many, because it may be the only one with something to do.
const FEWEST: usize = 1 << 13;
/// If more are left in the end, half of them are enough.
const NEEDED: usize = 3 << 15;

pub struct Sample {
    pub values: Vec<i64>,
    /// It has one in 2 to the power of this many values.
    halvings: u32,
    /// How many of the next rows come before the one that's taken.
    skipped: usize,
    most: usize,
    random: u64,
}

impl Sample {
    pub fn new(threads: usize) -> Sample {
        Sample { values: vec![], halvings: 0, skipped: 0, most: Self::most(threads), random: 0x9e37_79b9_7f4a_7c15 }
    }

    /// How many values one can have, without those of the last batch.
    pub fn most(threads: usize) -> usize {
        (ENOUGH / threads).max(FEWEST)
    }

    /// Writes down which of the next rows are taken, and returns how many there are.
    pub fn choose(&mut self, rows: usize, numbers: &mut [u32]) -> usize {
        let mut count = 0;
        while self.skipped < rows {
            numbers[count] = self.skipped as u32;
            count += 1;
            self.skipped += 1 + self.distance();
        }
        self.skipped -= rows;
        count
    }

    /// Has to come after new values.
    pub fn shrink(&mut self) {
        while self.values.len() > self.most {
            self.halve();
        }
    }

    /// The number of rows between two that are taken. If each one has the same chance, that's how such a distance is distributed.
    fn distance(&mut self) -> usize {
        if self.halvings == 0 {
            return 0;
        }
        // Never 0.
        let part = ((self.next() >> 11) + 1) as f64 / (1u64 << 53) as f64;
        (part.ln() / (-(-(self.halvings as f64)).exp2()).ln_1p()) as usize
    }

    /// Like [SplitMix64](https://doi.org/10.1145/2660193.2660195).
    fn next(&mut self) -> u64 {
        self.random = self.random.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mixed = (self.random ^ self.random >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ mixed >> 31
    }

    fn halve(&mut self) {
        let mut kept = 0;
        for start in (0..self.values.len()).step_by(64) {
            let bits = self.next();
            for at in start..self.values.len().min(start + 64) {
                self.values[kept] = self.values[at];
                kept += (bits >> (at - start) & 1) as usize;
            }
        }
        self.values.truncate(kept);
        self.halvings += 1;
        // Whatever was skipped so far says nothing about the next rows.
        self.skipped = self.distance();
    }

    /// Puts two samples together. Before that, both have to have the same share of their values.
    pub fn merge(&mut self, mut other: Sample) {
        let halvings = self.halvings.max(other.halvings);
        for sample in [&mut *self, &mut other] {
            while sample.halvings < halvings {
                sample.halve();
            }
        }
        self.values.append(&mut other.values);
    }

    /// How large the sample is, and what has these ranks in there. Without any values, all of it is 0.
    pub fn finish(mut self, ranks: &[Rank]) -> Vec<i64> {
        while self.values.len() > NEEDED {
            self.halve();
        }
        let count = self.values.len();
        if count == 0 {
            return vec![0; 1 + ranks.len()];
        }
        let mut rows: Vec<usize> = ranks.iter().map(|rank| rank.row(count)).collect();
        rows.sort_unstable();
        rows.dedup();
        select(&mut self.values, 0, &rows);
        let number = |rank: &Rank| if rank.is_value() { self.values[rank.row(count)] } else { rank.distance(count).to_bits() as i64 };
        [count as i64].into_iter().chain(ranks.iter().map(number)).collect()
    }
}

/// Moves the values that belong into these rows there. They are in order, and `start` is the row of the first value.
fn select(values: &mut [i64], start: usize, rows: &[usize]) {
    let Some(&middle) = rows.get(rows.len() / 2) else { return };
    let (before, _, after) = values.select_nth_unstable(middle - start);
    let (first, last) = rows.split_at(rows.len() / 2);
    select(before, start, first);
    select(after, middle + 1, &last[1..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::Fraction;

    /// Whatever the order of the values is, and however uneven threads share them.
    #[test]
    fn all_values_have_the_same_chance() {
        const VALUES: usize = 3_000_000;
        for shares in [&[1.0][..], &[0.5, 0.5], &[0.98, 0.01, 0.01], &[0.25; 4]] {
            let mut start = 0;
            let mut samples = shares.iter().map(|share| {
                let mut sample = Sample::new(8);
                let end = start + (share * VALUES as f64) as usize;
                let mut numbers = [0; 1000];
                for first in (start..end).step_by(1000) {
                    let count = sample.choose((end - first).min(1000), &mut numbers);
                    sample.values.extend(numbers[..count].iter().map(|number| (first + *number as usize) as i64));
                    sample.shrink();
                }
                start = end;
                sample
            });
            let mut all = samples.next().unwrap();
            samples.for_each(|sample| all.merge(sample));
            let size = all.values.len();
            assert!(size > FEWEST / 3, "{size}");
            // Each tenth of the values has about a tenth of the sample.
            let mut tenths = [0usize; 10];
            all.values.iter().for_each(|value| tenths[*value as usize * 10 / VALUES] += 1);
            let error = 5.0 * (size as f64 * 0.09).sqrt();
            assert!(tenths.iter().all(|tenth| (*tenth as f64 - size as f64 / 10.0).abs() < error), "{shares:?}: {tenths:?}");
            let median = all.finish(&[Rank::First(Fraction::HALF)])[1];
            assert!((median as f64 / VALUES as f64 - 0.5).abs() < 2.5 / (size as f64).sqrt(), "{median}");
        }
    }

    #[test]
    fn few_values_are_exact() {
        let mut random = 1u64;
        for count in [0, 1, 2, 3, 100, FEWEST] {
            let mut sample = Sample::new(64);
            sample.values = (0..count).map(|_| { random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1); (random >> 40) as i64 % 1000 }).collect();
            sample.shrink();
            let mut sorted = sample.values.clone();
            sorted.sort_unstable();
            let fractions = [(0, 1), (1, 4), (1, 2), (9, 10), (1, 1)].map(|(part, of)| Fraction::new(part, of).unwrap());
            let ranks: Vec<Rank> = fractions.into_iter().flat_map(|fraction| [Rank::First(fraction), Rank::Below(fraction), Rank::Above(fraction)]).collect();
            let expected = ranks.iter().map(|rank| if count == 0 { 0 } else { sorted[rank.row(count)] });
            assert_eq!(sample.finish(&ranks), [count as i64].into_iter().chain(expected).collect::<Vec<_>>());
        }
    }
}
