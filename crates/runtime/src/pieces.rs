//! Memory for the texts of `string_agg` in the order of the table, and how they become a single one for each group. See [`compiler::pieces`].

use crate::{Result, kernels::compile, limit::QueryMemory, text::Texts};
use backend::Kernel;
use compiler::{
    ConstantText, GroupState, Layout, Text,
    pieces::{COPIES_AHEAD, Copy, CopyFn, Far, FinishTexts, FinishTextsFn, Merged, Part, Piece, copy_pieces, least_room},
};
use std::{arch::asm, ops::Range, ptr::{null, null_mut}};

/// Where a thread's pieces go. They stay until the end of the query, because all kinds of groups can refer to them.
pub struct PieceRoom<'a> {
    texts: Texts<'a>,
    /// How much a row or a group needs, or 0 if its groups have no texts.
    least: usize,
    memory: &'a QueryMemory,
}

impl<'a> PieceRoom<'a> {
    /// `separators` are those of a group's texts.
    pub fn new(separators: &[(usize, ConstantText)], memory: &'a QueryMemory) -> Self {
        PieceRoom { texts: Texts::new(memory), least: separators.iter().map(|(_, separator)| least_room(separator.bytes().len())).sum(), memory }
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
        let part = fields.cast::<Part>();
        let mut before = null();
        for piece in unsafe { compiler::pieces::pieces_of(*part) } {
            let [bytes, rest] = unsafe { Piece::bytes(piece, separator.bytes()) };
            let len = bytes.len() + rest.len();
            let new = self.texts.allocate((size_of::<Piece>() + len).next_multiple_of(8))?.cast::<Piece>();
            unsafe {
                new.write(Piece { before, place: (*piece).place, len: len as u32, room: len.max(1) as u32 });
                let to = new.add(1).cast::<u8>();
                to.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
                to.add(bytes.len()).copy_from_nonoverlapping(rest.as_ptr(), rest.len());
            }
            before = new;
        }
        unsafe { *part = Part { merged: null(), piece: before } };
        Ok(())
    }

    /// Starts with new memory. The old one is returned, and is gone after that.
    pub fn start_again(&mut self) -> Texts<'a> {
        std::mem::replace(&mut self.texts, Texts::new(self.memory))
    }
}

impl Drop for PieceRoom<'_> {
    fn drop(&mut self) {
        self.start_again().leave();
    }
}

/// How many groups it goes through at once, so that the CPU doesn't have to wait for each piece on its own.
const AT_ONCE: usize = 16;

/// From this many bytes on, other threads help. If there are few groups, they have nothing else to do.
const LARGE: usize = 4 << 20;

/// Puts the texts of complete groups together.
pub struct Finisher<'a> {
    /// The offset of the three fields.
    at: usize,
    separator: &'a [u8],
    threads: usize,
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
    pub fn new(layout: &Layout, (field, separator): &'a (usize, ConstantText), threads: usize) -> Self {
        let bytes = separator.bytes();
        Finisher {
            at: layout.fields[*field].offset,
            separator: bytes,
            threads,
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
            if !found.is_sorted_by_key(|(place, _)| *place) {
                found.sort_unstable_by_key(|(place, _)| *place);
            }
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
        let (count, bytes) = (copies.len(), new.iter().map(|(_, len)| len).sum::<usize>());
        copies.extend([Copy::NONE; COPIES_AHEAD]);
        let (copy, copies) = (unsafe { self.copy.function::<CopyFn>() }, copies.as_ptr().addr());
        let run = |range: Range<usize>| {
            // The kernel writes a bit more than each piece has. The next one replaces that, but after the last one comes what another thread copies.
            let copies = copies as *const Copy;
            let Some(count) = range.len().checked_sub(1) else { return };
            unsafe {
                if count > 0 {
                    copy(copies.add(range.start), count);
                }
                let Copy { from, to, len } = *copies.add(range.start + count);
                to.copy_from_nonoverlapping(from, len);
            }
        };
        let threads = (bytes / LARGE + 1).min(self.threads);
        if threads > 1 {
            let size = count.div_ceil(threads);
            std::thread::scope(|scope| (0..threads).for_each(|thread| _ = scope.spawn(move || run((thread * size).min(count)..((thread + 1) * size).min(count)))));
        } else {
            run(0..count);
        }
        for (slot, (start, len)) in slots.iter().zip(new) {
            let text = Text::new(unsafe { std::slice::from_raw_parts(start, len) });
            unsafe { slot.add(self.at).cast::<[u64; 3]>().write([text.first, text.rest, 1]) };
        }
        Ok(())
    }
}

fn prefetch(address: *const u8) {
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
