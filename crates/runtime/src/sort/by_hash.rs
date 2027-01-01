//! Rows that are sorted only to have those of each group next to each other, if they don't fit into memory: for window functions, medians, and texts and lists of a whole group.
//!
//! 1. Once most of the memory limit is in use, each thread moves its rows to parts by the hash of their group, whenever a chunk is full. So all rows of a group are in the same part. The last parts go
//!    to disk first, and the others stay in memory.
//! 2. At the end, one part after the other is read, and calculated as if it was all there is. If they are small, each thread takes one.
//! 3. If a part is too large for that, its rows are written once more, to smaller ones by other bits of the hash. A single group has to fit, so there's nothing for rows without any keys.

use super::{groups::Groups, on_disk::{SortOnDisk, numbers_of, read_together}};
use crate::{
    Result,
    limit::MustFit,
    rows::Chunk,
    schedule::{Cancel, in_parallel},
    spill::{parts::{MOST_PARTS, OfPart, PartWriter, Split, by_part, split_all}},
    text::Texts,
};
use compiler::Bytes;
use std::sync::Mutex;

/// How often the same rows are written, before a part that's still too large just has to fit.
const MOST_ROUNDS: u32 = 3;

/// What becomes of the parts goes on to groups, a stored result or a file, which take up to three quarters of the memory before they write something. So no more than this part of the limit is certain to be
/// left for the parts themselves, however much there is at the start.
const SHARE: usize = 4;

/// What's done with the rows of each part.
pub trait Calculate<'a>: Sync {
    /// What a thread needs for passing on what was calculated. There's never more than one for each of them, because what it collects can stay in memory until it's enough.
    type Thread: Send;

    /// What the rows are, for a note.
    const ROWS: &str;
    /// Those that have to be there at the same time, such as the ones "of one group".
    const TOGETHER: &'static str;

    /// How much memory it takes, if the rows have so many bytes, without and with their texts.
    fn needs(&self, rows: usize, all: usize) -> usize;

    fn thread(&self) -> Result<Self::Thread>;

    /// Calculates a part with so many threads. Texts of rows are right after them.
    fn calculate(&self, rows: Vec<Chunk<'a>>, threads: usize, cancel: &Cancel) -> Result<Calculated<'a>>;

    fn pass_on(&self, thread: &mut Self::Thread, rows: Chunk<'a>) -> Result<()>;
}

/// What becomes of a part.
pub struct Calculated<'a> {
    pub rows: Vec<Chunk<'a>>,
    /// Where texts are that these have the addresses of. They stay until all rows were passed on.
    pub kept: (Vec<Chunk<'a>>, Vec<Texts<'a>>),
}

/// The hash of everything that has to be the same for two rows to be in the same group.
fn hash(row: &[i64], group: &Groups) -> u64 {
    let mix = |hash: u64, word: u64| {
        let product = (hash ^ word) as u128 * 0x9e37_79b9_7f4a_7c15;
        (product >> 64) as u64 ^ product as u64
    };
    let (whole, rest) = (group.bits / 64, group.bits % 64);
    let mut all = row[..whole].iter().fold(0x2545_f491_4f6c_dd1d, |all, word| mix(all, *word as u64));
    if rest > 0 {
        all = mix(all, row[whole] as u64 >> (64 - rest));
    }
    for text in &group.order.texts[..group.texts] {
        let text = Bytes { first: row[text.at] as u64, rest: row[text.at + 1] as u64 };
        all = mix(all, text.len() as u64);
        for bytes in unsafe { text.bytes() }.chunks(8) {
            let mut word = [0; 8];
            word[..bytes.len()].copy_from_slice(bytes);
            all = mix(all, u64::from_le_bytes(word));
        }
    }
    all
}

/// Copies rows to their parts. They still have the same texts. In each `round`, other bits of the hash decide.
pub fn move_to_parts(rows: &[i64], group: &Groups, round: u32, split: &Split, parts: &mut PartWriter) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let (words, count) = (group.order.words, split.chosen.parts());
    let part = |row: &[i64]| ((hash(row, group).rotate_left(16 * round) as u128 * count as u128) >> 64) as u32;
    let of_rows: Vec<u32> = rows.chunks_exact(words).map(part).collect();
    let mut new = vec![0; count];
    of_rows.iter().for_each(|part| new[*part as usize] += words * 8);
    let mut places = parts.places(&new)?;
    for (row, part) in rows.chunks_exact(words).zip(of_rows) {
        let place = &mut places[part as usize];
        unsafe {
            place.copy_from_nonoverlapping(row.as_ptr().cast(), words);
            *place = place.add(words);
        }
    }
    Ok(())
}

/// Calculates all parts one after the other, and returns what the threads have at the end. Each thread's rows have to be in its writer.
pub fn in_parts<'a, C: Calculate<'a>>(calculate: &C, on_disk: &SortOnDisk<'a>, split: &Split, writers: Vec<PartWriter<'_, 'a>>, cancel: &Cancel) -> Result<Vec<C::Thread>> {
    let (first, count) = (split.chosen.first(), split.chosen.parts());
    let all = by_part(writers, count);
    if first < count {
        let [written, before] = on_disk.rows.spill.written().map(|bytes| bytes.div_ceil(1 << 20));
        cancel.note(|| format!("  {} of {count} parts of the {} went to disk, {before} MB so far, and {written} after compressing them", count - first, C::ROWS));
    }
    let parts = Parts { calculate, on_disk, group: on_disk.group.as_ref().expect("otherwise, the rows can't be split"), idle: Mutex::default(), cancel };
    parts.all(all, 1)?;
    Ok(parts.idle.into_inner().unwrap())
}

struct Parts<'s, 'a, C: Calculate<'a>> {
    calculate: &'s C,
    on_disk: &'s SortOnDisk<'a>,
    group: &'s Groups<'a>,
    /// What threads have that do nothing right now.
    idle: Mutex<Vec<C::Thread>>,
    cancel: &'s Cancel,
}

impl<'a, C: Calculate<'a>> Parts<'_, 'a, C> {
    /// `round` is how often the rows were written.
    fn all(&self, all: Vec<OfPart<'a>>, round: u32) -> Result<()> {
        let rows = &self.on_disk.rows;
        // If each thread has room for one, it takes it from start to end. Otherwise, all threads work on the same one.
        let mut small = vec![];
        for part in all {
            let (of_rows, bytes) = part.bytes();
            if of_rows == 0 {
                continue;
            }
            let (needed, most) = (self.calculate.needs(of_rows, bytes), self.most());
            let is_too_large = needed > most.min(rows.options.sort.largest_range) && !part.blocks.is_empty() && round <= MOST_ROUNDS;
            if !is_too_large && needed * rows.options.threads <= most {
                small.push(part);
                continue;
            }
            self.each(std::mem::take(&mut small))?;
            if is_too_large {
                self.split_again(part, round)?;
            } else {
                // It's only still too large if most of its rows belong together.
                let must_fit = (needed > most).then(|| MustFit::Rows(of_rows / rows.size, C::TOGETHER));
                rows.memory.needs(must_fit, || self.together(part))?;
            }
        }
        self.each(small)
    }

    /// How much memory all threads together may take for parts.
    fn most(&self) -> usize {
        let memory = self.on_disk.rows.memory;
        (memory.left() / 4 * 3).min(memory.limit() / SHARE)
    }

    fn thread(&self) -> Result<C::Thread> {
        let idle = self.idle.lock().unwrap().pop();
        idle.map_or_else(|| self.calculate.thread(), Ok)
    }

    /// Runs a function for each task, and keeps what threads have for the next time.
    fn run<T: Send>(&self, tasks: Vec<T>, run: impl Fn(&mut C::Thread, T) -> Result<()> + Sync) -> Result<()> {
        let threads = self.on_disk.rows.options.threads.min(tasks.len()).max(1);
        let done = in_parallel(threads, tasks.into_iter(), self.cancel, || self.thread(), run)?;
        self.idle.lock().unwrap().extend(done);
        Ok(())
    }

    /// Each thread takes a part, and then the next one.
    fn each(&self, parts: Vec<OfPart<'a>>) -> Result<()> {
        if parts.is_empty() {
            return Ok(());
        }
        self.run(parts, |thread, part| {
            let rows = part.pieces().map(|piece| self.on_disk.rows.rows_of(piece).map(Chunk::from_disk)).collect::<Result<_>>()?;
            let Calculated { rows, kept: _kept } = self.calculate.calculate(rows, 1, self.cancel)?;
            rows.into_iter().try_for_each(|rows| self.calculate.pass_on(thread, rows))
        })
    }

    /// All threads read a part together, calculate it, and pass it on.
    fn together(&self, part: OfPart<'a>) -> Result<()> {
        let threads = self.on_disk.rows.options.threads;
        let rows = read_together(self.on_disk, part, self.cancel)?;
        let Calculated { rows, kept: _kept } = self.calculate.calculate(rows, threads, self.cancel)?;
        self.run(rows, |thread, rows| self.calculate.pass_on(thread, rows))
    }

    /// Writes a part that's too large once more, in smaller ones.
    fn split_again(&self, part: OfPart<'a>, round: u32) -> Result<()> {
        let rows = &self.on_disk.rows;
        let (of_rows, bytes) = part.bytes();
        // They should be small enough even if they aren't equally large.
        let count = (self.calculate.needs(of_rows, bytes) * 2).div_ceil(self.most().min(rows.options.sort.largest_range).max(1)).clamp(4, MOST_PARTS);
        let split = rows.split(count, 0, usize::MAX);
        let all = split_all(rows, &split, part.pieces(), self.cancel, |rows, parts| move_to_parts(numbers_of(rows), self.group, round, &split, parts))?;
        let largest = all.iter().map(|part| part.bytes().0).max().unwrap_or(0);
        self.cancel.note(|| format!("  a part of the {} was too large with {} of them, and got {} smaller ones", C::ROWS, of_rows / 8 / self.group.order.words, all.len()));
        // If nearly all rows are in one group, that doesn't help the next time, either. Then it just has to fit.
        self.all(all, if largest > of_rows / 4 * 3 { MOST_ROUNDS + 1 } else { round + 1 })
    }
}
