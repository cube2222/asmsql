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
//! every piece is searched for quotes first, and waits if those before it aren't done with that. This also makes sure that the
//! first line of a file is known before others are processed, because it says where the columns are. JSON files that don't have an object in each line
//! work in the same way, see `objects.rs`.

use super::{Format, compressed::More, marks::Marks, objects::{self, Nesting, Seen}};
use crate::{
    Result,
    limit::{QueryMemory, ReadMemory, Reservation},
    schedule::{BufferPool, Fetched},
};
use compiler::LINES_SLACK;
use std::{
    collections::BTreeMap,
    ops::{Deref, Range},
    sync::{Arc, Mutex},
};

/// What someone who reads a file from start to end has to remember after a piece. What that means is up to the format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State(pub u8);

/// How many different states there can be. The first one is where files start.
pub const STATES: usize = 4;

/// What comes before a piece. That decides what the bytes in it mean.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Before {
    pub state: State,
    pub nesting: Nesting,
}

/// What comes after a piece, for each state before it.
#[derive(Clone, Copy, Debug)]
pub struct After {
    pub states: [State; STATES],
    /// How many more brackets are open than before it. Only for JSON, like what follows.
    pub depths: [i64; STATES],
    /// `None` if it's empty.
    pub seen: Option<Seen>,
}

impl After {
    pub fn new(states: [State; STATES]) -> After {
        After { states, depths: [0; STATES], seen: None }
    }

    pub fn of(self, before: Before) -> Before {
        let state = before.state.0 as usize;
        let nesting = self.seen.map_or(before.nesting, |seen| objects::after(before.nesting, self.depths[state], seen));
        Before { state: self.states[state], nesting }
    }
}

/// A piece of a file.
pub struct Piece {
    pub file: usize,
    pub number: usize,
    /// Its place in the file.
    pub start: u64,
    pub data: Fetched,
    /// What the format has found out about it.
    pub marks: Marks,
    /// What comes after it, if there are states.
    pub after: Option<After>,
    /// Where the rest of it comes from, if that's not all.
    pub more: More,
}

impl Piece {
    fn has_more(&self) -> bool {
        !matches!(self.more, More::Nothing)
    }
}

impl Deref for Piece {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.data.ranges[0]
    }
}

/// A line that was in more than one piece, or the first one of a file.
pub struct Joined<'a> {
    /// It ends with a line break, even if the file doesn't. After that come [`LINES_SLACK`] more bytes.
    bytes: Vec<u8>,
    _reservation: Reservation<'a>,
    /// Where it starts in the file.
    pub start: u64,
    /// The number of the piece that it ends in, or how many there are if it ends with the file.
    pub ends_in: usize,
    pub is_first: bool,
}

impl<'a> Joined<'a> {
    fn new(parts: Vec<Part<'a>>, ends_in: usize, is_first: bool, memory: &'a QueryMemory) -> Result<Self> {
        let room = parts.iter().map(|part| part.bytes.len()).sum::<usize>() + 1 + LINES_SLACK;
        let _reservation = memory.reserve(room)?;
        let mut bytes = Vec::with_capacity(room);
        parts.iter().for_each(|part| bytes.extend(&part.bytes));
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        bytes.resize(bytes.len() + LINES_SLACK, 0);
        Ok(Joined { bytes, _reservation, start: parts[0].start, ends_in, is_first })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.bytes.len() - LINES_SLACK]
    }
}

/// The pieces of a file that aren't done yet. What's copied counts towards the memory of the query, because a line can be as long as the file.
pub struct Split<'a> {
    progress: Mutex<Progress<'a>>,
    memory: &'a QueryMemory,
}

struct Progress<'a> {
    /// The first piece that waits, and what comes before it.
    next: usize,
    before: Before,
    /// Whether somebody still has to go through the rest of the piece before that, so the state isn't known yet.
    is_open: bool,
    /// What there is of the first line of the file, until it's complete, and if the format needs it.
    first_line: Option<(Vec<u8>, Reservation<'a>)>,
    /// Pieces that wait for this.
    waiting: BTreeMap<usize, Piece>,
    is_abandoned: bool,
    parts: BTreeMap<usize, Part<'a>>,
}

/// A part of a line that isn't complete. Pieces count from 1 here, and have an even and an odd number each. The first one is
/// for what comes before the end of the first line, and the second one for what comes after the last one.
pub struct Part<'a> {
    bytes: Vec<u8>,
    reservation: Reservation<'a>,
    start: u64,
    /// Whether neither the start nor the end of the line is in it, but only the middle.
    is_middle: bool,
}

impl Part<'_> {
    /// Adds bytes that come right after it.
    pub fn add(&mut self, bytes: &[u8]) -> Result<()> {
        // It often grows by more than it has to.
        self.reservation.grow_to(2 * (self.bytes.len() + bytes.len()))?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
}

impl<'a> Split<'a> {
    /// For a file with this many pieces.
    pub fn new(pieces: usize, needs_first_line: bool, memory: &'a QueryMemory) -> Self {
        let part = || Part { bytes: vec![], reservation: memory.nothing(), start: 0, is_middle: false };
        // The start and the end of the file are parts of the first and the last line.
        let parts = BTreeMap::from([(1, part()), (2 * (pieces + 1), part())]);
        let first_line = needs_first_line.then(|| (vec![], memory.nothing()));
        let progress = Progress { next: 0, before: Before::default(), is_open: false, first_line, waiting: BTreeMap::new(), is_abandoned: false, parts };
        Split { progress: Mutex::new(progress), memory }
    }

    /// Finds out what comes before a piece, and returns all pieces for which that's certain now. The first one should be
    /// processed right away, and others can be passed on. If the first line ends in one of them, `see_first_line` gets it before
    /// anyone gets the piece. Without states, that's not known, and nothing has to wait.
    pub fn arrange(&self, mut piece: Piece, format: &dyn Format, columns: &[usize], pool: &Arc<BufferPool>, memory: &ReadMemory, see_first_line: impl Fn(&[u8])) -> Result<Vec<(Piece, Option<Before>)>> {
        // This takes a while, and others can do the same for their pieces.
        let before = piece.marks.size();
        piece.after = format.explore(&mut piece.data, columns, &mut piece.marks, pool);
        if piece.after.is_none() {
            return Ok(vec![(piece, None)]);
        }
        memory.add(piece.marks.size().saturating_sub(before));
        let mut progress = self.progress.lock().unwrap();
        if progress.is_abandoned {
            return Ok(vec![]);
        }
        progress.waiting.insert(piece.number, piece);
        progress.go_on(format, see_first_line)
    }

    /// Nobody needs the other pieces of the file, so they shouldn't wait for each other, and take memory meanwhile.
    pub fn abandon(&self) {
        let mut progress = self.progress.lock().unwrap();
        progress.is_abandoned = true;
        progress.waiting.clear();
    }

    /// The same once somebody has gone through all of a piece that had more than its first bytes, given what comes after it.
    pub fn close(&self, before: Before, format: &dyn Format, see_first_line: impl Fn(&[u8])) -> Result<Vec<(Piece, Option<Before>)>> {
        let mut progress = self.progress.lock().unwrap();
        (progress.before, progress.is_open) = (before, false);
        progress.go_on(format, see_first_line)
    }

    /// What comes before the end of the file, once all pieces were searched.
    pub fn end(&self) -> Before {
        self.progress.lock().unwrap().before
    }

    /// Adds more bytes of the first line of the file, if it isn't complete, and whether it's over after these.
    pub fn go_on_with_first_line(&self, bytes: &[u8], is_over: bool, see_first_line: impl Fn(&[u8])) -> Result<()> {
        self.progress.lock().unwrap().add_to_first_line(bytes, is_over, &see_first_line)
    }

    /// A part of a line that starts at this place of the file, without anything in it yet.
    pub fn part(&self, start: u64) -> Part<'a> {
        Part { bytes: vec![], reservation: self.memory.nothing(), start, is_middle: false }
    }

    /// A line that starts and ends in the same piece.
    pub fn line_of(&self, part: Part<'a>, piece: usize) -> Result<Joined<'a>> {
        Joined::new(vec![part], piece, false, self.memory)
    }

    /// Keeps the end of a line that has started before a piece, and returns the line if it's complete.
    pub fn end_line(&self, piece: usize, part: Part<'a>) -> Result<Option<Joined<'a>>> {
        self.progress.lock().unwrap().add(2 * (piece + 1), part, self.memory)
    }

    /// The same for the start of the last line of a piece.
    pub fn start_line(&self, piece: usize, part: Part<'a>) -> Result<Option<Joined<'a>>> {
        self.progress.lock().unwrap().add(2 * (piece + 1) + 1, part, self.memory)
    }

    /// The same if no line ends in a piece.
    pub fn middle_of_line(&self, piece: usize, part: Part<'a>) -> Result<Option<Joined<'a>>> {
        self.end_line(piece, Part { is_middle: true, ..part })
    }

    /// Keeps the ends of a piece, given where the lines in between are, and returns the lines that are complete now.
    pub fn join(&self, piece: &Piece, lines: &Option<Range<usize>>) -> Result<Vec<Joined<'a>>> {
        let number = 2 * (piece.number + 1);
        let part = |range: Range<usize>, is_middle| -> Result<Part> {
            let reservation = self.memory.reserve(range.len())?;
            Ok(Part { start: piece.start + piece.marks.place(range.start), bytes: piece[range].to_vec(), reservation, is_middle })
        };
        let new = match lines {
            None => vec![(number, part(0..piece.len(), true)?)],
            Some(lines) => vec![(number, part(0..lines.start, false)?), (number + 1, part(lines.end..piece.len(), false)?)],
        };
        let mut progress = self.progress.lock().unwrap();
        new.into_iter().filter_map(|(number, part)| progress.add(number, part, self.memory).transpose()).collect()
    }
}

impl<'a> Progress<'a> {
    /// Returns the pieces that don't have to wait anymore.
    fn go_on(&mut self, format: &dyn Format, see_first_line: impl Fn(&[u8])) -> Result<Vec<(Piece, Option<Before>)>> {
        let mut done = vec![];
        while !self.is_open && let Some(mut piece) = self.waiting.remove(&self.next) {
            let before = self.before;
            self.before = piece.after.expect("there are states").of(before);
            self.is_open = piece.has_more();
            self.next += 1;
            if self.first_line.is_some() {
                let lines = format.lines(&piece.data.ranges[0], before.state, &mut piece.marks);
                self.add_to_first_line(&piece[..lines.as_ref().map_or(piece.len(), |lines| lines.start)], lines.is_some(), &see_first_line)?;
            }
            done.push((piece, Some(before)));
        }
        Ok(done)
    }

    fn add_to_first_line(&mut self, bytes: &[u8], is_over: bool, see_first_line: &impl Fn(&[u8])) -> Result<()> {
        if let Some((line, reservation)) = &mut self.first_line {
            // It often grows by more than it has to.
            reservation.grow_to(2 * (line.len() + bytes.len()))?;
            line.extend(bytes);
            if is_over {
                see_first_line(line);
                self.first_line = None;
            }
        }
        Ok(())
    }

    /// Adds a part, and returns its line if that's complete.
    fn add(&mut self, number: usize, part: Part<'a>, memory: &'a QueryMemory) -> Result<Option<Joined<'a>>> {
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
            return Ok(None);
        }
        let parts: Vec<Part> = [first].into_iter().chain((first + 1..=last).step_by(2)).filter_map(|number| self.parts.remove(&number)).collect();
        Joined::new(parts, last / 2 - 1, first == 1, memory).map(Some)
    }
}
