//! Memory for the texts of `string_agg` in the order of the table, and how they become a single one for each group. See [`compiler::pieces`].

use crate::{Options, Result, kernels::compile, limit::QueryMemory, text::{LeftTexts, Texts}};
use backend::Kernel;
use compiler::{
    Bytes, ConstantText, GroupState, Layout, TEXT_SLACK,
    pieces::{self, COPIES_AHEAD, Copy, CopyFn, Far, FinishTexts, FinishTextsFn, Merged, Part, Piece, copy_pieces, least_room},
};
use std::{arch::asm, ops::Range, ptr::{null, null_mut}};

/// Where a thread's pieces go. They stay until all groups are done, because all kinds of them can refer to them.
pub struct PieceRoom<'a> {
    texts: Texts<'a>,
    /// How much a row or a group needs, or 0 if its groups have no texts.
    least: usize,
    memory: &'a QueryMemory,
    left: &'a LeftTexts<'a>,
}

impl<'a> PieceRoom<'a> {
    /// `separators` are those of a group's texts. At the end, the pieces go to `left`.
    pub fn new(separators: &[(usize, ConstantText)], memory: &'a QueryMemory, left: &'a LeftTexts<'a>) -> Self {
        PieceRoom { texts: Texts::new(memory), least: separators.iter().map(|(_, separator)| least_room(separator.bytes().len())).sum(), memory, left }
    }

    /// How much memory it has taken, which is about as much as the texts have.
    pub fn bytes(&self) -> usize {
        self.texts.bytes()
    }

    /// Lets generated code add pieces for this many rows or groups.
    pub fn start(&mut self, state: &mut GroupState, rows: usize) -> Result<()> {
        if self.least > 0 {
            let bytes = rows * self.least;
            let room = self.texts.room(bytes)?;
            (state.pieces, state.pieces_end, state.far_pieces) = (room.next, unsafe { room.end.sub(bytes) }, null_mut());
        }
        Ok(())
    }

    /// Copies the texts that generated code has left, so that none of them needs the batch anymore.
    ///
    /// # Safety
    /// Generated code must have run with the state from `start`, and the batch must still be there.
    pub unsafe fn finish(&mut self, state: &GroupState) -> Result<()> {
        if self.least == 0 {
            return Ok(());
        }
        self.texts.room(0)?.next = state.pieces;
        let mut piece = state.far_pieces;
        while !piece.is_null() {
            let far = unsafe { &mut *piece.add(1).cast::<Far>() };
            // Pieces need an aligned address.
            let to = self.texts.allocate(far.text.len().next_multiple_of(8))?;
            unsafe { to.copy_from_nonoverlapping(far.text.bytes().as_ptr(), far.text.len()) };
            far.text.rest = to as u64;
            piece = far.next;
        }
        Ok(())
    }

    /// Copies all pieces of a group, whose first field this is. Only the new ones are needed for it afterwards.
    ///
    /// # Safety
    /// There has to be such a group, and its pieces.
    pub unsafe fn copy_again(&mut self, fields: *mut u8, separator: &ConstantText) -> Result<()> {
        let pieces::Texts { part, only } = unsafe { &mut *fields.cast() };
        if *only != 0 {
            return Ok(());
        }
        let mut before = null();
        for piece in unsafe { pieces::pieces_of(*part) } {
            let parts = unsafe { Piece::bytes(piece, separator.bytes()) };
            let len = parts.iter().map(|part| part.len()).sum::<usize>();
            let new = self.texts.allocate((size_of::<Piece>() + len).next_multiple_of(8))?.cast::<Piece>();
            unsafe {
                new.write(Piece { before, place: (*piece).place, len: len as u32, room: len.max(1) as u32 });
                let mut to = new.add(1).cast::<u8>();
                for part in parts {
                    to.copy_from_nonoverlapping(part.as_ptr(), part.len());
                    to = to.add(part.len());
                }
            }
            before = new;
        }
        *part = Part { merged: null(), piece: before };
        Ok(())
    }

    /// Starts with new memory. The old one is returned, and is gone after that.
    pub fn start_again(&mut self) -> Texts<'a> {
        std::mem::replace(&mut self.texts, Texts::new(self.memory))
    }
}

impl Drop for PieceRoom<'_> {
    fn drop(&mut self) {
        self.start_again().leave(self.left);
    }
}

/// How many groups it goes through at once, so that the CPU doesn't have to wait for each piece on its own.
const AT_ONCE: usize = 16;

/// Puts the texts of complete groups together.
pub struct Finisher<'a> {
    /// The offset of the three fields.
    at: usize,
    separator: &'a [u8],
    threads: usize,
    large: usize,
    kernel: Kernel,
    copy: Kernel,
}

/// What a thread needs for that.
#[derive(Default)]
pub struct Buffers {
    /// Groups with several pieces.
    others: Vec<*mut u8>,
    groups: Vec<Pieces>,
    copies: Vec<Copy>,
}

/// Those of a group.
#[derive(Default)]
struct Pieces {
    /// What's still to be looked at.
    merged: Vec<*const Merged>,
    ends: Vec<*const Piece>,
    piece: Option<*const Piece>,
    found: Vec<(u64, *const Piece)>,
}

// The pointers only mean something while it's used.
unsafe impl Send for Buffers {}

impl<'a> Finisher<'a> {
    pub fn new(layout: &Layout, (field, separator): &'a (usize, ConstantText), options: &Options) -> Self {
        let bytes = separator.bytes();
        Finisher {
            at: layout.fields[*field].offset,
            separator: bytes,
            threads: options.threads,
            large: options.groups.large_texts,
            kernel: compile(|| FinishTexts::new(layout, *field, bytes.len()).generate()),
            copy: compile(copy_pieces),
        }
    }

    /// Does it for all groups in some slots. New texts go to `texts`.
    ///
    /// # Safety
    /// There have to be this many slots that nobody else uses, and all of their pieces.
    pub unsafe fn finish(&self, slots: *const u8, count: usize, texts: &mut Texts, buffers: &mut Buffers) -> Result<()> {
        buffers.others.clear();
        buffers.others.reserve(count + 1);
        unsafe {
            let others = self.kernel.function::<FinishTextsFn>()(slots, count, buffers.others.as_mut_ptr());
            buffers.others.set_len(others);
        }
        let Buffers { others, groups, copies } = buffers;
        groups.resize_with(AT_ONCE, Pieces::default);
        others.chunks(AT_ONCE).try_for_each(|slots| unsafe { self.put_together(slots, groups, copies, texts) })
    }

    unsafe fn put_together(&self, slots: &[*mut u8], groups: &mut [Pieces], copies: &mut Vec<Copy>, texts: &mut Texts) -> Result<()> {
        for (slot, group) in slots.iter().zip(&mut *groups) {
            group.found.clear();
            group.add(unsafe { *slot.add(self.at).cast::<Part>() });
        }
        // Each of them takes a step, and then the next one. By the time it's the first one's turn again, its next piece is there.
        while groups[..slots.len()].iter_mut().fold(false, |any, group| unsafe { group.step() } | any) {}

        copies.clear();
        let mut new: Vec<(*const u8, usize)> = Vec::with_capacity(slots.len());
        for Pieces { found, .. } in &mut groups[..slots.len()] {
            // The last one was found first, unless several threads had some.
            found.reverse();
            // Those of each thread are in order, and this makes use of that.
            found.sort_by_key(|(place, _)| *place);
            let bytes = found.iter().map(|(_, piece)| unsafe { Piece::bytes(*piece, self.separator) });
            let len = bytes.clone().flatten().map(<[u8]>::len).sum::<usize>();
            u32::try_from(len).map_err(|_| crate::Error::TextTooLong)?;
            let mut to = texts.allocate(len)?;
            new.push((to, len - self.separator.len()));
            for part in bytes.flatten().filter(|part| !part.is_empty()) {
                copies.push(Copy { from: part.as_ptr(), to, len: part.len() });
                to = unsafe { to.add(part.len()) };
            }
        }
        // Only a large group needs help. If there are many of them, other threads already have the others.
        let (count, largest) = (copies.len(), new.iter().map(|(_, len)| *len).max().unwrap_or(0));
        copies.extend([Copy::NONE; COPIES_AHEAD]);
        let (copy, copies) = (unsafe { self.copy.function::<CopyFn>() }, &Copies(copies));
        let threads = (largest / self.large + 1).min(self.threads);
        if threads > 1 {
            std::thread::scope(|scope| parts(count, threads).for_each(|part| _ = scope.spawn(move || unsafe { copies.copy(copy, part) })));
        } else if count > 0 {
            unsafe { copy(copies.0.as_ptr(), count) };
        }
        for (slot, (start, len)) in slots.iter().zip(new) {
            let text = Bytes::new(unsafe { std::slice::from_raw_parts(start, len) });
            unsafe { slot.add(self.at).cast::<[u64; 3]>().write([text.first, text.rest, 1]) };
        }
        Ok(())
    }
}

/// All that has to be copied, followed by [`COPIES_AHEAD`] more. Those of a group are next to each other where they go.
struct Copies<'a>(&'a [Copy]);

// Each thread copies other ones.
unsafe impl Sync for Copies<'_> {}

/// Splits this many copies between threads.
fn parts(count: usize, threads: usize) -> impl Iterator<Item = Range<usize>> {
    let size = count.div_ceil(threads).max(1);
    (0..count).step_by(size).map(move |first| first..count.min(first + size))
}

impl Copies<'_> {
    /// Copies some of them, while other threads may do that with the ones before and after them.
    ///
    /// The kernel writes up to [`TEXT_SLACK`] bytes after each piece. What comes next replaces that, but after the last one, that's up to another thread, which may be
    /// done already. So all pieces that end close to there are copied exactly, however many these are.
    ///
    /// # Safety
    /// Everything has to be there, and nobody else copies the same ones.
    unsafe fn copy(&self, kernel: CopyFn, part: Range<usize>) {
        let copies = &self.0[part.clone()];
        let end_of = |piece: &Copy| piece.to.addr() + piece.len;
        let Some(end) = copies.last().map(end_of) else { return };
        // Another group can be anywhere else in memory, and has room of its own after it.
        let are_close = copies.iter().rev().take_while(|piece| end.wrapping_sub(end_of(piece)) < TEXT_SLACK).count();
        let (others, close) = copies.split_at(copies.len() - are_close);
        unsafe {
            if !others.is_empty() {
                kernel(others.as_ptr(), others.len());
            }
            close.iter().for_each(|Copy { from, to, len }| to.copy_from_nonoverlapping(*from, *len));
        }
    }
}

pub fn prefetch(address: *const u8) {
    unsafe { asm!("prfm pldl1keep, [{address}]", address = in(reg) address, options(nostack, preserves_flags, readonly)) };
}

impl Pieces {
    fn add(&mut self, Part { merged, piece }: Part) {
        if !merged.is_null() {
            prefetch(merged.cast());
            self.merged.push(merged);
        }
        if !piece.is_null() {
            prefetch(piece.cast());
            self.ends.push(piece);
        }
    }

    /// Looks at the next one. Returns whether there was any.
    unsafe fn step(&mut self) -> bool {
        if let Some(piece) = self.piece.take().or_else(|| self.ends.pop()) {
            let Piece { before, place, .. } = unsafe { &*piece };
            self.found.push((*place, piece));
            if !before.is_null() {
                prefetch(before.cast());
                self.piece = Some(*before);
            }
            return true;
        }
        let Some(merged) = self.merged.pop() else { return false };
        unsafe { (*merged).0 }.into_iter().for_each(|part| self.add(part));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parts of threads one after the other, starting with the last one. So everything that a part writes after its end replaces what's right.
    #[test]
    fn parts_never_change_the_ones_after_them() {
        let kernel = compile(copy_pieces);
        let mut seed = 1u64;
        let mut below = |n: usize| (random::next(&mut seed) % n as u64) as usize;
        for _ in 0..2000 {
            let most = [3, 12, 40, 200][below(4)];
            let pieces: Vec<Vec<u8>> = (0..below(60)).map(|_| (0..1 + below(most)).map(|_| 1 + below(255) as u8).chain([0; TEXT_SLACK]).collect()).collect();
            let len = |piece: &Vec<u8>| piece.len() - TEXT_SLACK;
            let expected: Vec<u8> = pieces.iter().flat_map(|piece| &piece[..len(piece)]).copied().collect();
            let mut found = vec![0u8; expected.len() + TEXT_SLACK];
            let mut at = 0;
            let mut copies: Vec<Copy> = pieces.iter().map(|piece| {
                at += len(piece);
                Copy { from: piece.as_ptr(), to: found[at - len(piece)..].as_mut_ptr(), len: len(piece) }
            }).collect();
            let count = copies.len();
            copies.extend([Copy::NONE; COPIES_AHEAD]);
            let parts: Vec<Range<usize>> = parts(count, 1 + below(5)).collect();
            assert_eq!(parts.iter().cloned().flatten().collect::<Vec<_>>(), (0..count).collect::<Vec<_>>());
            parts.into_iter().rev().for_each(|part| unsafe { Copies(&copies).copy(kernel.function(), part) });
            assert_eq!(found[..expected.len()], expected);
        }
    }
}
