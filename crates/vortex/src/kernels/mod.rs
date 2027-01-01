//! Kernels that take numbers through a chain of encodings, such as unpacking them, adding a number, and making them larger.
//!
//! What a kernel does is a [`Chain`], and there's one for each different one. Everything else is passed on as arguments, so all pieces and files share them. Some chains need two of them, because
//! not all steps are [faster](Chain::split) in the same loop.
//!
//! Runs, moments and [texts] have kernels of their own.

mod generate;
mod moments;
mod run;
mod runs;
mod texts;

pub use run::{Dictionary, Kernel, MORE, Ranges, SearchTables, Stored, Symbols, TOGETHER, Table, Tokens, as_bytes, find_texts, put_moments_together, repeat_runs};
pub use texts::{AFTER_LIMIT, LONGEST_SYMBOL, LONGEST_TOKEN};

/// Where numbers come from, and what happens to them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Chain {
    pub source: Source,
    pub steps: Vec<Step>,
}

/// Numbers in the file. All sizes are in bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// See [`Packed`](crate::packed::Packed). There's at least one bit.
    Packed { word: usize, width: usize },
    /// Right after each other.
    Plain { word: usize },
}

/// Each step has its arguments after those of the steps before it, with 64 bits each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// Adds a number, which is the argument. What doesn't fit is cut off.
    Add,
    /// 0, 1, 2, 3 become 0, -1, 1, -2.
    ZigZag,
    /// More bits for each number, with or without its sign.
    Widen { to: usize, signed: bool },
    /// Whole numbers become floats of the same size, and are multiplied with two others.
    Scale,
    /// Values with 32 or 64 bits from a dictionary, whose address is the argument. It always comes last.
    LookUp { to: usize },
    /// The same for small dictionaries, whose values have `bytes` bytes. The first bytes of all values come first, then all second ones, and so on, always `entries` of them, which are 16 or 64.
    LookUpBytes { entries: usize, bytes: usize },
}

impl Source {
    pub fn word(self) -> usize {
        match self {
            Source::Packed { word, .. } | Source::Plain { word } => word,
        }
    }
}

impl Step {
    /// How many arguments it has.
    pub fn arguments(self) -> usize {
        match self {
            Step::ZigZag | Step::Widen { .. } => 0,
            Step::Add | Step::LookUp { .. } | Step::LookUpBytes { .. } => 1,
            Step::Scale => 2,
        }
    }

    /// Whether it takes codes. This is always the first step.
    pub fn looks_up(self) -> bool {
        matches!(self, Step::LookUp { .. } | Step::LookUpBytes { .. })
    }

    /// How many bits its results have.
    pub fn result(self, word: usize) -> usize {
        match self {
            Step::Add | Step::ZigZag | Step::Scale => word,
            Step::Widen { to, .. } | Step::LookUp { to } => to,
            Step::LookUpBytes { bytes, .. } => 8 * bytes,
        }
    }
}

impl Chain {
    /// How many bits each result has.
    pub fn result(&self) -> usize {
        self.steps.iter().fold(self.source.word(), |word, step| step.result(word))
    }

    /// Splits off the steps after unpacking that get a kernel of their own. This is the only place that decides about it. Any other rule here works as well.
    ///
    /// Doing them in the same loop saves a store and a load, 0.02 to 0.04 ns for each number on Graviton5:
    ///
    /// - **Adding a number, and twice as many bits,** take 12 to 21% less time in the same loop.
    /// - **Four or eight times as many bits** take up to 25% more. A block isn't in the order of its rows, so the results are written here and there, which matters if they are much larger.
    /// - **Looking up, and floats,** make 0 to 7% of a difference. On their own, they don't depend on how many bits were packed, so there are fewer kernels.
    /// - **Zigzag** would take 17% less, but it's rare.
    ///
    /// All numbers are in our [notes](../../../../docs/research/20261230-vortex.md#one-kernel-for-a-chain-or-one-for-each-level).
    fn split(mut self) -> (Chain, Option<Chain>) {
        let Source::Packed { word, .. } = self.source else { return (self, None) };
        let together = match self.steps[..] {
            [Step::Widen { to, .. }, Step::Add, ..] if to == 2 * word => 2,
            [Step::Widen { to, .. }, ..] if to == 2 * word => 1,
            [Step::Add, ..] => 1,
            _ => 0,
        };
        let later = self.steps.split_off(together);
        let source = Source::Plain { word: self.result() };
        (self, (!later.is_empty()).then_some(Chain { source, steps: later }))
    }

    /// How many vectors go through the steps together.
    fn vectors(&self) -> usize {
        let least = self.least_vectors();
        if let Some(Step::LookUp { .. }) = self.steps.last() {
            // Single values need far more registers.
            return least;
        }
        // Best write whole cache lines, because it takes up to twice as long to write a bit of one, and then of another.
        let written = 16 * self.result() / self.source.word();
        least.max((64 / written).min(8))
    }

    /// Codes with more than 8 bits are made narrower for [`Step::LookUpBytes`], and then these fill a whole vector.
    fn least_vectors(&self) -> usize {
        let mut word = self.source.word();
        for step in &self.steps {
            if let Step::LookUpBytes { .. } = step {
                return word / 8;
            }
            word = step.result(word);
        }
        1
    }
}
