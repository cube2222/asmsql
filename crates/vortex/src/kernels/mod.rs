//! Kernels that take numbers through a whole chain of encodings in a single loop, such as unpacking codes, looking them up, and adding a number.
//!
//! What a kernel does is a [`Chain`], and there's one for each different one. Everything else is passed on as arguments, so all pieces and files share them.

mod generate;
mod run;
mod runs;

pub use run::{Dictionary, Kernel, MORE, Stored, Table, repeat_runs};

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
