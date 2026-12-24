//! Splits files into pieces that are processed on their own, and puts the lines together that reach from one piece into
//! the next.
//!
//! ```text
//! piece 0                 piece 1                  piece 2
//! first⏎line⏎line⏎li      ne⏎line⏎line⏎line⏎lin    e⏎line⏎line
//!       └───────┘            └────────────┘          └────┘       in place, where they are in the file
//! └───┘          └──────────┘               └───────┘      └──┘   copied, by whoever finds the last part
//! ```
//!
//! So nothing is read twice, and lines can be longer than a piece. The first line of a file is always handled like this,
//! because it can be a header.
//!
//! In CSV files, a line break can also be a part of a value. Whether it is depends on the quotes in all pieces before. So
//! every piece is searched for quotes first, and waits if those before it aren't done with that.

use super::{Format, Lines};
use crate::schedule::Fetched;
use compiler::LINES_SLACK;
use std::{
    collections::BTreeMap,
    ops::{Deref, Range},
    sync::Mutex,
};

/// What someone who reads a file from start to end has to remember after a piece. What that means is up to the format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State(pub u8);

/// How many different states there can be. The first one is where files start.
pub const STATES: usize = 4;

/// What a piece looks like if it starts in a certain state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shape {
    /// The state after it.
    pub end: State,
    /// From the end of the first line to the end of the last one, after their line breaks. `None` if no line ends here.
    pub lines: Option<Range<usize>>,
    /// See [`Lines::has_quotes`].
    pub has_quotes: bool,
}

/// A piece of a file.
pub struct Piece {
    pub file: usize,
    pub number: usize,
    /// Its place in the file.
    pub start: u64,
    pub data: Fetched,
}

impl Deref for Piece {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.data.ranges[0]
    }
}

/// A line that was in more than one piece, or the first one of a file.
#[derive(Debug, PartialEq)]
pub struct Joined {
    /// It ends with a line break, even if the file doesn't. After that come [`LINES_SLACK`] more bytes.
    bytes: Vec<u8>,
    /// Where it starts in the file.
    pub start: u64,
    /// The number of the piece that it ends in, or how many there are if it ends with the file.
    pub ends_in: usize,
}

impl Joined {
    pub fn lines(&self) -> Lines<'_> {
        Lines { bytes: &self.bytes[..self.bytes.len() - LINES_SLACK], has_quotes: true }
    }
}

/// The pieces of a file that aren't done yet.
pub struct Split(Mutex<Progress>);

struct Progress {
    /// The first piece whose state isn't known, and the state before it.
    next: usize,
    state: State,
    /// Pieces that wait for this, and what they look like in each state.
    waiting: BTreeMap<usize, (Piece, [Shape; STATES])>,
    parts: BTreeMap<usize, Part>,
}

/// A part of a line that isn't complete. Pieces count from 1 here, and have an even and an odd number each. The first one is
/// for what comes before the end of the first line, and the second one for what comes after the last one.
struct Part {
    bytes: Vec<u8>,
    start: u64,
    /// Whether neither the start nor the end of the line is in it, but only the middle.
    is_middle: bool,
}

impl Split {
    /// For a file with this many pieces.
    pub fn new(pieces: usize) -> Self {
        let part = || Part { bytes: vec![], start: 0, is_middle: false };
        // The start and the end of the file are parts of the first and the last line.
        let parts = BTreeMap::from([(1, part()), (2 * (pieces + 1), part())]);
        Split(Mutex::new(Progress { next: 0, state: State::default(), waiting: BTreeMap::new(), parts }))
    }

    /// Finds out where lines start in a piece, and returns all pieces for which that's certain now. The first one should be
    /// processed right away, and others can be passed on.
    pub fn arrange(&self, piece: Piece, format: &dyn Format) -> Vec<(Piece, Shape)> {
        if !format.has_states() {
            let shape = format.shape(&piece, State::default());
            return vec![(piece, shape)];
        }
        let progress = self.0.lock().unwrap();
        let state = (progress.next == piece.number).then_some(progress.state);
        // Searching takes a while, and others can do the same for their pieces.
        drop(progress);
        let shapes = match state {
            Some(state) => {
                let shape = format.shape(&piece, state);
                [(); STATES].map(|()| shape.clone())
            }
            None => format.shapes(&piece),
        };
        let mut progress = self.0.lock().unwrap();
        progress.waiting.insert(piece.number, (piece, shapes));
        let mut done = vec![];
        let next = progress.next;
        while let Some((piece, shapes)) = progress.waiting.remove(&(next + done.len())) {
            let shape = shapes[progress.state.0 as usize].clone();
            progress.state = shape.end;
            done.push((piece, shape));
        }
        progress.next += done.len();
        done
    }

    /// Keeps the ends of a piece, and returns the lines that are complete now.
    pub fn join(&self, piece: &Piece, shape: &Shape) -> Vec<Joined> {
        let number = 2 * (piece.number + 1);
        let part = |range: Range<usize>, is_middle| Part { start: piece.start + range.start as u64, bytes: piece[range].to_vec(), is_middle };
        let new = match &shape.lines {
            None => vec![(number, part(0..piece.len(), true))],
            Some(lines) => vec![(number, part(0..lines.start, false)), (number + 1, part(lines.end..piece.len(), false))],
        };
        let mut progress = self.0.lock().unwrap();
        new.into_iter().filter_map(|(number, part)| progress.add(number, part)).collect()
    }
}

impl Progress {
    /// Adds a part, and returns its line if that's complete.
    fn add(&mut self, number: usize, part: Part) -> Option<Joined> {
        self.parts.insert(number, part);
        let is_middle = |number: usize| self.parts.get(&number).is_some_and(|part| part.is_middle);
        // Odd numbers are starts of lines.
        let mut first = number;
        while first % 2 == 0 {
            first = if is_middle(first - 2) { first - 2 } else { first - 1 };
        }
        let mut last = number + number % 2;
        while is_middle(last) {
            last += 2;
        }
        if !self.parts.contains_key(&first) || !self.parts.contains_key(&last) {
            return None;
        }
        let parts: Vec<Part> = [first].into_iter().chain((first + 1..=last).step_by(2)).filter_map(|number| self.parts.remove(&number)).collect();
        let mut bytes = Vec::with_capacity(parts.iter().map(|part| part.bytes.len()).sum::<usize>() + 1 + LINES_SLACK);
        parts.iter().for_each(|part| bytes.extend(&part.bytes));
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        bytes.resize(bytes.len() + LINES_SLACK, 0);
        Some(Joined { bytes, start: parts[0].start, ends_in: last / 2 - 1 })
    }
}
