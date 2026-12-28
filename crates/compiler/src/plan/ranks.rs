//! Where quantiles are among the sorted values of a group.
//!
//! ```text
//! 5 values        1     2     4     7     10
//! a quarter       |     ↑                         percentile_cont(0.25)
//! 0.3 of them     |     └──↑──┘                   percentile_cont(0.3): below, above, and a fifth of the way between the two
//! ```

/// A number from 0 to 1. It's exact, so 0.07 of 100 values are 7 of them. With floats, it would be a bit more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Fraction {
    part: u64,
    of: u64,
}

impl Fraction {
    pub fn as_float(self) -> f64 {
        self.part as f64 / self.of as f64
    }

    pub const HALF: Fraction = Fraction { part: 1, of: 2 };

    /// `None` if it's larger than 1.
    pub fn new(part: u64, of: u64) -> Option<Fraction> {
        let (mut divisor, mut rest) = (of, part);
        while rest > 0 {
            (divisor, rest) = (rest, divisor % rest);
        }
        (part <= of).then(|| Fraction { part: part / divisor, of: of / divisor })
    }

    /// The number with the fewest digits that is this float, of either size. After 18 of them, it's rounded.
    pub fn of_float<F: Copy + Into<f64> + ToString>(number: F) -> Option<Fraction> {
        if !(0.0..=1.0).contains(&number.into()) {
            return None;
        }
        // This never has an exponent.
        let digits = number.to_string();
        let (whole, digits) = digits.split_once('.').unwrap_or((&digits, ""));
        let digits = &digits[..digits.len().min(18)];
        let number = |digits: &str| if digits.is_empty() { 0 } else { digits.parse::<u64>().expect("these are at most 18 digits") };
        let of = 10u64.pow(digits.len() as u32);
        Fraction::new(number(whole.trim_start_matches('-')) * of + number(digits), of)
    }

    /// What's missing to 1.
    pub fn rest(self) -> Fraction {
        Fraction { part: self.of - self.part, of: self.of }
    }

    /// Whether it's 0 or 1.
    pub fn is_end(self) -> bool {
        self.of == 1
    }

    /// This part of a number, rounded down, and what's left, as a part of 1.
    fn times(self, number: usize) -> (usize, f64) {
        // Most groups are small.
        if let Some(product) = self.part.checked_mul(number as u64) {
            return ((product / self.of) as usize, (product % self.of) as f64 / self.of as f64);
        }
        let product = self.part as u128 * number as u128;
        ((product / self.of as u128) as usize, (product % self.of as u128) as f64 / self.of as f64)
    }
}

/// One of the sorted values of a group, or something about its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rank {
    /// The last value that isn't after this part of the way from the first to the last one, and the first one that isn't before it.
    Below(Fraction),
    Above(Fraction),
    /// How far it is from the first of these to that place, if they are 1 apart. That's a float with 64 bits.
    Between(Fraction),
    /// The first value for which at least this part of all values aren't after it.
    First(Fraction),
    /// The last value for which at least this part of all values aren't before it.
    Last(Fraction),
}

impl Rank {
    pub fn is_value(self) -> bool {
        !matches!(self, Rank::Between(_))
    }

    /// The number of the value, if there are this many, and at least one.
    pub fn row(self, count: usize) -> usize {
        let rounded_up = |(whole, rest): (usize, f64)| whole + (rest > 0.0) as usize;
        match self {
            Rank::Below(fraction) | Rank::Between(fraction) => fraction.times(count - 1).0,
            Rank::Above(fraction) => rounded_up(fraction.times(count - 1)),
            Rank::First(fraction) => rounded_up(fraction.times(count)).max(1) - 1,
            Rank::Last(fraction) => count - rounded_up(fraction.times(count)).max(1),
        }
    }

    /// See [`Between`](Rank::Between).
    pub fn distance(self, count: usize) -> f64 {
        if let Rank::Between(fraction) = self { fraction.times(count - 1).1 } else { 0.0 }
    }

    /// About where it is, from 0 to 1.
    pub fn part(self) -> f64 {
        let part = |Fraction { part, of }: Fraction| part as f64 / of as f64;
        match self {
            Rank::Below(fraction) | Rank::Above(fraction) | Rank::Between(fraction) | Rank::First(fraction) => part(fraction),
            Rank::Last(fraction) => 1.0 - part(fraction),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractions_are_exact() {
        assert_eq!(Fraction::new(50, 100), Some(Fraction::HALF));
        assert_eq!(Fraction::new(0, 100), Fraction::new(0, 1));
        assert_eq!([1.5, -0.1, f64::NAN].map(Fraction::of_float::<f64>), [None; 3]);
        assert_eq!([0.0, -0.0, 1.0, 0.5].map(Fraction::of_float::<f64>), [Fraction::new(0, 1), Fraction::new(0, 1), Fraction::new(1, 1), Some(Fraction::HALF)]);
        assert_eq!((Fraction::of_float(0.07), Fraction::of_float(0.07f32)), (Fraction::new(7, 100), Fraction::new(7, 100)));
        // With more digits than fit.
        assert_eq!(Fraction::of_float(1e-30), Fraction::new(0, 1));
        // The largest one below 1.
        assert_eq!(Fraction::of_float(1.0 - f64::EPSILON / 2.0).unwrap().rest(), Fraction::new(1, 10u64.pow(16)).unwrap());
    }

    #[test]
    fn rows_of_ranks() {
        let of = |rank: fn(Fraction) -> Rank, fraction: f64| [1, 2, 4, 5, 100].map(|count| rank(Fraction::of_float(fraction).unwrap()).row(count));
        assert_eq!((of(Rank::Below, 0.5), of(Rank::Above, 0.5)), ([0, 0, 1, 2, 49], [0, 1, 2, 2, 50]));
        assert_eq!((of(Rank::First, 0.5), of(Rank::Last, 0.5)), ([0, 0, 1, 2, 49], [0, 1, 2, 2, 50]));
        assert_eq!((of(Rank::First, 0.07), of(Rank::Last, 0.07)), ([0, 0, 0, 0, 6], [0, 1, 3, 4, 93]));
        for rank in [Rank::Below, Rank::Above, Rank::First] {
            assert_eq!((of(rank, 0.0), of(rank, 1.0)), ([0; 5], [0, 1, 3, 4, 99]));
        }
        assert_eq!((of(Rank::Last, 0.0), of(Rank::Last, 1.0)), ([0, 1, 3, 4, 99], [0; 5]));
        let distance = |fraction: f64, count: usize| Rank::Between(Fraction::of_float(fraction).unwrap()).distance(count);
        assert_eq!([distance(0.3, 1), distance(0.3, 4), distance(0.3, 5), distance(0.25, 5), distance(0.5, 1 << 40)], [0.0, 0.9, 0.2, 0.0, 0.5]);
        // Without any rounding, even if the product doesn't fit in 64 bits.
        assert_eq!(Rank::First(Fraction::new(333_333_333_333_333_333, 10u64.pow(18)).unwrap()).row(3_000_000), 999_999);
    }
}
