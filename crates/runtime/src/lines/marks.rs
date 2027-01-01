//! Marks for the ends of values and lines in a piece of a CSV file, with a bit for each byte. The kernels for them, and what
//! they do with quotes, are in the crate for kernels.
//!
//! A piece can start in the middle of a value in quotes, which only becomes known once all pieces before it have been searched. But
//! after a few values, it usually doesn't matter anymore. In the wrong state, a string seems to end where the next one starts. Then
//! its first character comes right after a quote, where only a delimiter would make sense, and its last quote is in the middle of a
//! value. From the next delimiter on, everything is right. So the start of a piece is marked for every state, and the rest once.

use super::{objects::Objects, split::{STATES, State}};
use ::kernels::{cached::{marker, unquote}, generate::lines::csv::{Before, MARKED_AT_ONCE, Marked, Marker, Unquoted}};
use std::ops::Range;

/// At the start of a file, if there was nothing before except for empty lines. These don't count.
pub const EMPTY: State = State(0);
/// Where a value can start. After a quote in a value that started with one, it's the same: either that was the end of it, or
/// another quote continues it.
pub const START: State = State(1);
/// In a value, or after one in quotes.
const INSIDE: State = State(2);
const QUOTED: State = State(3);

/// What can come before the first line: other line breaks, and the bytes of the mark that says that a file is in UTF-8.
pub fn is_nothing(byte: &u8) -> bool {
    b"\r\n\xef\xbb\xbf".contains(byte)
}

/// How many numbers with marks to look at before checking again whether all states are the same.
const AT_ONCE: usize = 4;

/// The marks of some bytes. This keeps its memory, for the next ones.
#[derive(Default)]
pub struct Marks {
    /// The ends of values, which includes those of lines.
    separators: Vec<u64>,
    breaks: Vec<u64>,
    quotes: Vec<u64>,
    len: usize,
    /// How many numbers come before the first quote. Their marks are right, unless all of that is in quotes.
    before_quotes: usize,
    /// What comes after that for each state but the first one, until all of them are the same: separators and line breaks.
    firsts: [[Vec<u64>; 2]; STATES - 1],
    /// The marks for JSON.
    pub objects: Objects,
}

impl Marks {
    /// How many bytes it takes.
    pub fn size(&self) -> usize {
        let all = [&self.separators, &self.breaks, &self.quotes].into_iter().chain(self.firsts.iter().flatten());
        all.map(|marks| marks.capacity() * size_of::<u64>()).sum::<usize>() + self.objects.size()
    }

    /// How far something is from the start of the piece as it is in the file, given how far it is now.
    pub fn place(&self, at: usize) -> u64 {
        (at - self.objects.added().partition_point(|added| (*added as usize) < at)) as u64
    }

    /// Marks some bytes. [`LINES_SLACK`](::kernels::generate::lines::LINES_SLACK) more bytes must be readable. Returns the state after
    /// them for each one in which they could start. The marks can only be used after [`Marks::start_in`].
    pub fn mark(&mut self, bytes: &[u8], kind: Marker) -> [State; STATES] {
        if bytes.is_empty() {
            // Nothing comes out of some parts of a compressed file.
            (self.len, self.before_quotes) = (0, 0);
            self.firsts.iter_mut().flatten().for_each(|marks| marks.clear());
            return [EMPTY, START, INSIDE, QUOTED];
        }
        let [start, inside, quoted] = self.mark_from_all(bytes, kind);
        [if bytes.iter().all(is_nothing) { EMPTY } else { start }, start, inside, quoted]
    }

    fn mark_from_all(&mut self, bytes: &[u8], kind: Marker) -> [State; STATES - 1] {
        let (steps, count) = (bytes.len().div_ceil(MARKED_AT_ONCE), bytes.len().div_ceil(64));
        self.len = bytes.len();
        // Kernels also read the number after the last one.
        let room = 2 * steps + 1;
        for marks in [&mut self.separators, &mut self.breaks, &mut self.quotes].into_iter().filter(|marks| marks.len() < room) {
            marks.resize(room, 0);
        }
        self.firsts.iter_mut().flatten().for_each(|marks| marks.clear());
        let [separators, breaks, quotes] = [&mut self.separators, &mut self.breaks, &mut self.quotes].map(|marks| marks.as_mut_ptr());
        let marked = Marked { bytes: bytes.as_ptr(), separators, breaks, quotes };
        self.before_quotes = count.min(2 * unsafe { marker(kind)(&marked, steps) } as usize);
        // The search for lines ends here.
        self.breaks[count] = u64::MAX;
        // Whatever comes after the bytes doesn't count.
        let last = u64::MAX >> (count * 64 - bytes.len());
        for marks in [&mut self.separators, &mut self.breaks, &mut self.quotes] {
            marks[count - 1] &= last;
        }

        // In quotes, nothing changes until the first one. Without any, nothing ever is in quotes, but then nobody starts there.
        let ends_value = |at: usize| bytes[at] == kind.delimiter || bytes[at] == b'\n';
        if self.before_quotes == count {
            let after = if ends_value(bytes.len() - 1) { START } else { INSIDE };
            return [after, after, QUOTED];
        }
        let mut before = [START, INSIDE, QUOTED].map(|state| {
            let is_start = if self.before_quotes == 0 { state == START } else { ends_value(self.before_quotes * 64 - 1) };
            Before { quoted: if state == QUOTED { u64::MAX } else { 0 }, ends: (is_start as u64) << 63 }
        });
        let mut at = self.before_quotes;
        let differ = |a: &Before, b: &Before| (a.quoted, a.ends >> 63) != (b.quoted, b.ends >> 63);
        while at < count && before.iter().any(|other| differ(other, &before[0])) {
            let numbers = at..count.min(at + AT_ONCE);
            before.iter_mut().enumerate().for_each(|(state, before)| self.unquote(numbers.clone(), Some(state), before));
            at = numbers.end;
        }
        if at < count {
            self.unquote(at..count, None, &mut before[0]);
            before = [before[0]; STATES - 1];
        }
        before.map(|Before { quoted, ends }| match ends >> ((bytes.len() - 1) % 64) & 1 {
            _ if quoted != 0 => QUOTED,
            0 => INSIDE,
            _ => START,
        })
    }

    /// Removes the marks of everything in quotes. The others stay where they are, or are added to one of the `firsts`.
    fn unquote(&mut self, numbers: Range<usize>, first: Option<usize>, before: &mut Before) {
        let [separators, breaks] = [&mut self.separators, &mut self.breaks].map(|marks| marks[numbers.clone()].as_mut_ptr());
        let [separators_left, breaks_left] = match first {
            Some(state) => self.firsts[state].each_mut().map(|marks| {
                marks.resize(marks.len() + numbers.len(), 0);
                marks[numbers.start - self.before_quotes..].as_mut_ptr()
            }),
            None => [separators, breaks],
        };
        let unquoted = Unquoted { separators, breaks, quotes: self.quotes[numbers.clone()].as_ptr(), separators_left, breaks_left };
        unsafe { unquote()(&unquoted, numbers.len(), before) };
    }

    /// Has to be called once it's known in which state the bytes start.
    pub fn start_in(&mut self, state: State) {
        if state == QUOTED {
            self.separators[..self.before_quotes].fill(0);
            self.breaks[..self.before_quotes].fill(0);
        }
        for (marks, first) in [&mut self.separators, &mut self.breaks].into_iter().zip(&self.firsts[state.0.saturating_sub(1) as usize]) {
            marks[self.before_quotes..][..first.len()].copy_from_slice(first);
        }
    }

    /// From the end of the first line that ends at this place or later to the end of the last one, after their line breaks. `None` if
    /// there is none.
    pub fn lines(&self, from: usize) -> Option<Range<usize>> {
        let breaks = &self.breaks[..self.len.div_ceil(64)];
        let marks = |number: usize| if number == from / 64 { breaks[number] & u64::MAX << (from % 64) } else { breaks[number] };
        let first = (from / 64..breaks.len()).find(|number| marks(*number) != 0)?;
        let last = breaks.iter().rposition(|marks| *marks != 0)?;
        Some(first * 64 + marks(first).trailing_zeros() as usize + 1..(last + 1) * 64 - breaks[last].leading_zeros() as usize)
    }

    /// How many values there are in each of the first lines, apart from empty ones. That only works from the start of a file.
    pub fn values_per_line(&mut self, bytes: &[u8], delimiter: u8, quote: Option<u8>, most: usize) -> Vec<usize> {
        self.mark(bytes, Marker { delimiter, separators: true, quote });
        self.start_in(EMPTY);
        let (mut counts, mut count, mut start) = (vec![], 0, 0);
        for (number, (separators, breaks)) in self.separators.iter().zip(&self.breaks).enumerate().take(bytes.len().div_ceil(64)) {
            let (mut separators, mut breaks) = (*separators, *breaks);
            while breaks != 0 {
                let end = breaks.trailing_zeros();
                let line = u64::MAX >> (63 - end);
                count += (separators & line).count_ones() as usize;
                let end = number * 64 + end as usize;
                if !matches!(&bytes[start..end], b"" | b"\r") {
                    counts.push(count);
                }
                (count, start) = (0, end + 1);
                separators &= !line;
                breaks &= breaks - 1;
            }
            count += separators.count_ones() as usize;
            if counts.len() >= most {
                break;
            }
        }
        counts.truncate(most);
        counts
    }

    pub fn separators(&self) -> *const u64 {
        self.separators.as_ptr()
    }

    /// Where strings start and end. If there's no quote at all, this can have anything.
    pub fn quotes(&self) -> *const u64 {
        self.quotes.as_ptr()
    }

    pub fn breaks(&self) -> *const u64 {
        self.breaks.as_ptr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::kernels::generate::lines::LINES_SLACK;

    /// The state after a byte.
    fn next(state: State, byte: u8) -> State {
        match (state, byte) {
            // Either the end of a string, or half of a quote in it.
            (QUOTED, b'"') => START,
            (QUOTED, _) | (START, b'"') => QUOTED,
            (_, b',' | b'\n') => START,
            _ => INSIDE,
        }
    }

    /// Compares the marks for each state with those from looking at one byte after the other.
    fn check(bytes: &[u8], marks: &mut Marks) {
        let padded = [bytes, &[b'"'; LINES_SLACK]].concat();
        for from in [EMPTY, START, INSIDE, QUOTED] {
            let after = marks.mark(&padded[..bytes.len()], Marker { delimiter: b',', separators: true, quote: Some(b'"') });
            marks.start_in(from);
            // What comes before the first line only matters if there's nothing else.
            let (mut state, mut breaks) = (if from == EMPTY { START } else { from }, vec![]);
            for (at, byte) in bytes.iter().enumerate() {
                let is_set = |marks: &[u64]| marks[at / 64] >> (at % 64) & 1 == 1;
                let expected = (state != QUOTED && matches!(byte, b',' | b'\n'), state != QUOTED && *byte == b'\n');
                assert_eq!((is_set(&marks.separators), is_set(&marks.breaks)), expected, "{at} from {from:?} in {:?}", String::from_utf8_lossy(bytes));
                breaks.extend(expected.1.then_some(at + 1));
                state = next(state, *byte);
            }
            if from == EMPTY && bytes.iter().all(is_nothing) {
                state = EMPTY;
            }
            assert_eq!(after[from.0 as usize], state, "from {from:?} in {:?}", String::from_utf8_lossy(bytes));
            assert_eq!(marks.lines(0), breaks.first().map(|first| *first..*breaks.last().unwrap()));
            assert!(marks.breaks[bytes.len().div_ceil(64)] != 0, "nothing else stops the search for lines");
        }
    }

    #[test]
    fn all_states() {
        let mut marks = Marks::default();
        let mut seed = 1u64;
        let mut below = |n: usize| (random::next(&mut seed) % n as u64) as usize;
        for _ in 0..3000 {
            // Mostly text, with quotes in places where the kernels go from one number to the next.
            let mut bytes = vec![b'a'; 1 + below(700)];
            for _ in 0..below(20) {
                let at = if below(2) == 0 { below(bytes.len()) } else { (below(12) * 64 + below(3)).saturating_sub(1).min(bytes.len() - 1) };
                bytes[at] = b"\"\"\",\n\r"[below(6)];
            }
            check(&bytes, &mut marks);
        }
        check(b"\n\r\n", &mut marks);
        // After the first 256 bytes, all states are out of quotes. But only one of them can go on with another quote.
        check(&[b"a\"\"", &[b'a'; 252][..], b"\"\"b,c\",d\n"].concat(), &mut marks);
    }
}
