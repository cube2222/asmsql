//! The texts of a group for `string_agg`, in the order of the table.
//!
//! As long as a group only has a single short text, that's right in its [`Texts`]. After that, each thread appends them to a [`Piece`] of its own for each of its
//! groups, with a separator after each text. A new one starts if there's no room left, and with each morsel, because other threads can have the ones in between. So
//! the texts of a piece are always next to each other in the group:
//!
//! ```text
//! thread 1: group a → "x, y, " → "z, "        morsels 0 and 3
//! thread 2: group a → "u, v, w, "             morsel 1            →    "x, y, u, v, w, z"
//! ```
//!
//! Merging two parts of a group only makes a [`Merged`] that refers to both, unless one of them is a single short text, which is appended to the other one. Once a
//! group is complete, its pieces are put together in the order of their places. A group with a single one has its text there already.
//!
//! If there are many groups, each morsel only has a few rows of them. Then parts are merged in the order of the table, and pieces go on with the next morsel, see
//! [`GroupState::piece_shift`](crate::GroupState::piece_shift).

use crate::{
    Bytes, ConstantText, FieldType, Layout, SHORT_TEXT, TEXT_SLACK,
    decode_text::copy,
    lists::HAS_NULLS,
    text::{address, length, text_at},
};
use backend::{Builder, Cond, Function, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of, ptr::null};

/// Some texts of a group. Their bytes come right after this.
#[repr(C)]
#[derive(Debug)]
pub struct Piece {
    /// The one of the same thread before it, or null.
    pub before: *const Piece,
    /// The place of its first row, see [`GroupState::place`](crate::GroupState::place).
    pub place: u64,
    /// How many bytes it has, and how many there's room for. If that's 0, it's a [`Far`] one. Then the first one is 1, so that not even an empty text fits.
    pub len: u32,
    pub room: u32,
}

/// What comes after a piece that only has a single long text, which is somewhere else and has no separator after it. It's copied after the batch.
#[repr(C)]
#[derive(Debug)]
pub struct Far {
    pub text: Bytes,
    /// The next one that has to be copied, or null.
    pub next: *mut Piece,
    /// See [`Content::head`], and how many bytes of it there are.
    pub head: u32,
    pub head_len: u32,
}

/// Two parts of a group.
#[repr(C)]
#[derive(Debug)]
pub struct Merged(pub [Part; 2]);

/// The three fields of a group.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Texts {
    pub part: Part,
    /// If it isn't 0, there's only one short text so far. This is its place and 1, and its two numbers are in place of the part.
    pub only: u64,
}

/// Where all but a single short text are. Both can be null.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Part {
    pub merged: *const Merged,
    /// The last one that isn't in there.
    pub piece: *const Piece,
}

const HEAD: usize = size_of::<Piece>();

/// Longer texts are copied later, so that the room for a batch doesn't depend on how long its texts are.
const MOST_NEAR: usize = 256;

/// How much can be written after the last text.
const SLACK: usize = 32;

/// How much room pieces have, unless there's a longer text: twice as much as the one before needed, between these. More than 8 KB isn't faster, but a larger part of
/// it isn't used in the end.
const FIRST_ROOM: usize = 72;
const MOST_ROOM: usize = 8 << 10;

const FAR: usize = HEAD + size_of::<Far>();

/// The most bytes that a row can take: for a piece with the short text that was the only one before, and for a new piece or a merged one.
pub fn least_room(separator: usize) -> usize {
    size_of_piece(room_after_only(separator)) + size_of_piece(MOST_NEAR + separator).max(FAR).max(size_of::<Merged>())
}

/// How much room the piece has that starts with the short text that was the only one before.
fn room_after_only(separator: usize) -> usize {
    FIRST_ROOM.max(SHORT_TEXT + separator)
}

fn size_of_piece(room: usize) -> usize {
    (HEAD + room + SLACK).next_multiple_of(8)
}

impl Piece {
    /// Its bytes, with what comes before and after them.
    ///
    /// # Safety
    /// It has to be there for as long as the result is used.
    pub unsafe fn bytes<'a>(piece: *const Piece, separator: &'a [u8]) -> [&'a [u8]; 3] {
        unsafe {
            if (*piece).room > 0 {
                return [&[], std::slice::from_raw_parts(piece.add(1).cast(), (*piece).len as usize), &[]];
            }
            let far = &*piece.add(1).cast::<Far>();
            [std::slice::from_raw_parts((&raw const far.head).cast(), far.head_len as usize), far.text.bytes(), separator]
        }
    }
}

/// All pieces of a part, in any order. Simple, for tests.
///
/// # Safety
/// They have to be there.
pub unsafe fn pieces_of(part: Part) -> Vec<*const Piece> {
    let (mut left, mut found) = (vec![part], vec![]);
    while let Some(Part { merged, mut piece }) = left.pop() {
        while !piece.is_null() {
            found.push(piece);
            piece = unsafe { (*piece).before };
        }
        if !merged.is_null() {
            left.extend(unsafe { &(*merged).0 });
        }
    }
    found
}

/// The text of a group. `None` if there are no rows. Simple, for tests.
///
/// # Safety
/// Like [`pieces_of`].
pub unsafe fn joined(Texts { part, only }: Texts, separator: &[u8]) -> Option<Vec<u8>> {
    if only != 0 {
        let text = Bytes { first: part.merged as u64, rest: part.piece as u64 };
        return Some(unsafe { text.bytes() }.to_vec());
    }
    let mut pieces = unsafe { pieces_of(part) };
    pieces.sort_by_key(|piece| unsafe { (**piece).place });
    let all = pieces.iter().flat_map(|piece| unsafe { Piece::bytes(*piece, separator) }.concat()).collect::<Vec<u8>>();
    (!pieces.is_empty()).then(|| all[..all.len() - separator.len()].to_vec())
}

/// Memory for a piece with this text, for the interpreter.
pub fn simple_piece(before: *const Piece, place: u64, text: &[u8], separator: &[u8]) -> Box<[u64]> {
    let bytes = [text, separator].concat();
    let mut memory = vec![0u64; size_of_piece(bytes.len()) / 8];
    let piece = Piece { before, place, len: bytes.len() as u32, room: bytes.len().max(1) as u32 };
    unsafe {
        memory.as_mut_ptr().cast::<Piece>().write(piece);
        memory.as_mut_ptr().cast::<u8>().add(HEAD).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
    }
    memory.into()
}

/// What generated code has while it adds rows or groups.
#[derive(Clone, Copy)]
pub struct Pieces {
    /// Where the next one goes, and up to where they can have more room than they need.
    pub next: Var<P>,
    pub end: Var<P>,
    /// The list of those with [`Far`].
    pub far: Var<P>,
    /// See [`GroupState::piece_shift`](crate::GroupState::piece_shift).
    pub shift: Var<X>,
}

/// What a row adds to its group.
#[derive(Clone, Copy)]
pub struct Content {
    text: [Var<X>; 2],
    /// Four bytes that come before the text: its length, for [items](crate::lists::item) of `array_agg`.
    head: Option<Var<X>>,
    /// How many bytes both have.
    len: Var<X>,
}

const HEAD_OF_ITEM: usize = 4;

impl Content {
    pub fn text(f: &mut Builder, text: [Var<X>; 2]) -> Content {
        let len = length(f, text[0]);
        Content { text, head: None, len: f.variable(len) }
    }

    /// A text as an item, also if it's null.
    pub fn item(f: &mut Builder, text: [Var<X>; 2], present: Option<Val<X>>) -> Content {
        let (mut len, mut head) = (length(f, text[0]), length(f, text[0]));
        if let Some(present) = present {
            let (zero, null) = (f.constant::<X>(0), f.constant::<X>(HAS_NULLS as u64));
            len = f.select_x(present, Cond::Ne, zero, len, zero);
            head = f.select_x(present, Cond::Ne, zero, head, null);
        }
        let len = f.add_x_imm(len, HEAD_OF_ITEM);
        Content { text, head: Some(f.variable(head)), len: f.variable(len) }
    }

    /// Both numbers of the whole content as a text, which is only right if it's a short one.
    fn numbers(self, f: &mut Builder) -> [Val<X>; 2] {
        let Some(head) = self.head else { return self.text.map(|number| number.fixed()) };
        let [first, rest] = self.text;
        let (start, last) = (f.lsr_x(first, 32), f.lsl_x(rest, 32));
        let (rest, zero, only_head) = (f.orr_x(start, last), f.constant::<X>(0), f.compare_x_imm(self.len, Cond::Eq, HEAD_OF_ITEM));
        // There can be anything in place of a null.
        [f.add_x_lsl(self.len, head, 32), f.select_x(only_head, Cond::Eq, zero, rest, zero)]
    }

    /// How long the text itself is.
    fn text_len(self, f: &mut Builder) -> Val<X> {
        if self.head.is_some() { f.sub_x_imm(self.len, HEAD_OF_ITEM) } else { self.len.fixed() }
    }
}

impl Pieces {
    fn take(self, f: &mut Builder, bytes: Val<X>) {
        let after = f.add_p(self.next, bytes);
        f.set(self.next, after);
    }

    /// Appends something to what a group has, whose three fields are at this address. This starts new blocks.
    pub fn append(self, f: &mut Builder, part: Var<P>, content: Content, place: Var<X>, separator: &ConstantText) {
        let (short, no_other, new, far, fill, done) = (f.label(), f.label(), f.label(), f.label(), f.label(), f.label());
        let len = content.len;
        let size = f.add_x_imm(len, separator.bytes().len());
        let size = f.variable(size);
        self.no_only(f, part, separator);
        let (merged, before) = f.ldp_x(part, 0);
        let (merged, before) = (f.variable(merged), f.variable(before));
        let first_room = f.constant::<X>(FIRST_ROOM as u64);
        let (room, to) = (f.variable(first_room), f.uninitialized::<P>());
        f.branch_zero(before, no_other);
        let piece = address(f, before);
        let there = f.ldr_x(piece, offset_of!(Piece, place));
        let (used, most) = (f.ldr_w(piece, offset_of!(Piece, len)), f.ldr_w(piece, offset_of!(Piece, room)));
        // In the next morsel, there are about as many. Otherwise, there are at least twice as many.
        let twice = f.lsl_x(used, 1);
        let largest = f.constant::<X>(MOST_ROOM as u64);
        let twice = f.select_x(twice, Cond::Below, largest, twice, largest);
        let twice = f.select_x(twice, Cond::Above, first_room, twice, first_room);
        f.set(room, twice);
        let other = f.eor_x(there, place);
        let other = f.lsr_x_by(other, self.shift);
        f.branch_not_zero(other, new);
        let after = f.add_x(used, size);
        f.branch_x(after, Cond::Above, most, new);
        f.str_w(after, piece, offset_of!(Piece, len));
        let end = f.add_p(piece, used);
        let end = f.add_p_imm(end, HEAD);
        f.set(to, end);
        f.jump(fill);

        f.place(no_other);
        f.branch_not_zero(merged, new);
        f.branch_x_imm(len, Cond::BelowEq, SHORT_TEXT, short);
        f.jump(new);

        f.place(new);
        f.branch_x_imm(len, Cond::Above, MOST_NEAR, far);
        let one = f.constant::<X>(1);
        let least = f.select_x(size, Cond::Above, one, size, one);
        let room = f.select_x(room, Cond::Above, least, room, least);
        let bytes = whole_size(f, room);
        let (after, zero_p) = (f.add_p(self.next, bytes), f.constant::<P>(0));
        let [after, end] = [after, self.end.fixed()].map(|place| f.distance(place, zero_p));
        // There's always enough for this one.
        let room = f.select_x(after, Cond::BelowEq, end, room, least);
        let bytes = whole_size(f, room);
        let start = f.get(self.next);
        self.write_head(f, before.fixed(), place.fixed(), size.fixed(), room);
        f.str_p(start, part, 8);
        let first = f.add_p_imm(start, HEAD);
        f.set(to, first);
        self.take(f, bytes);
        f.jump(fill);

        f.place(far);
        let start = f.get(self.next);
        self.write_far(f, before.fixed(), place.fixed(), content);
        f.str_p(start, part, 8);
        f.jump(done);

        f.place(short);
        let [first, rest] = content.numbers(f);
        f.stp_x(first, rest, part, 0);
        let only = f.add_x_imm(place, 1);
        f.str_x(only, part, offset_of!(Texts, only));
        f.jump(done);

        f.place(fill);
        fill_in(f, to, content, separator);
        f.place(done);
    }

    /// If a group has a single short text, this makes a piece of it, so that there can be others. This starts new blocks.
    fn no_only(self, f: &mut Builder, part: Var<P>, separator: &ConstantText) {
        let (several, done) = (f.label(), f.label());
        let only = f.ldr_x(part, offset_of!(Texts, only));
        let only = f.variable(only);
        f.branch_not_zero(only, several);
        f.jump(done);
        f.place(several);
        let (first, rest) = f.ldp_x(part, 0);
        let text = [f.variable(first), f.variable(rest)];
        let content = Content::text(f, text);
        let (size, place, zero) = (f.add_x_imm(content.len, separator.bytes().len()), f.sub_x_imm(only, 1), f.constant::<X>(0));
        let room = room_after_only(separator.bytes().len());
        let (room, bytes) = (f.constant::<X>(room as u64), f.constant::<X>(size_of_piece(room) as u64));
        self.write_head(f, zero, place, size, room);
        let (start, zero_p) = (f.get(self.next), f.constant::<P>(0));
        let to = f.add_p_imm(start, HEAD);
        let (to, start) = (f.variable(to), f.distance(start, zero_p));
        f.stp_x(zero, start, part, 0);
        f.str_x(zero, part, offset_of!(Texts, only));
        self.take(f, bytes);
        fill_in(f, to, content, separator);
        f.jump(done);
        f.place(done);
    }

    /// The first or the last field of a group that only has this, unless `present` is 0. The one between them is [`Pieces::single`].
    pub fn only(f: &mut Builder, content: Content, present: Option<Val<X>>, place: Option<Var<X>>) -> Val<X> {
        let field = place.map(|place| f.add_x_imm(place, 1)).unwrap_or_else(|| content.numbers(f)[0]);
        let (short, zero) = (f.constant::<X>(SHORT_TEXT as u64), f.constant::<X>(0));
        let field = f.select_x(content.len, Cond::BelowEq, short, field, zero);
        present.map_or(field, |present| f.select_x(present, Cond::Ne, zero, field, zero))
    }

    /// The second field: a number of a short text, or the address of a new piece. This starts new blocks.
    pub fn single(self, f: &mut Builder, content: Content, present: Option<Var<X>>, place: Var<X>, separator: &ConstantText) -> Val<X> {
        let (far, long, done) = (f.label(), f.label(), f.label());
        let zero = f.mov_x_imm(0);
        let (none, result) = (f.constant::<X>(0), f.variable(zero));
        if let Some(present) = present {
            f.branch_zero(present, done);
        }
        let len = content.len;
        let [_, rest] = content.numbers(f);
        f.set(result, rest);
        f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);
        f.jump(done);
        f.place(long);
        let start = f.get(self.next);
        let to = f.add_p_imm(start, HEAD);
        let to = f.variable(to);
        let zero_p = f.constant::<P>(0);
        let start = f.distance(start, zero_p);
        f.set(result, start);
        f.branch_x_imm(len, Cond::Above, MOST_NEAR, far);
        let size = f.add_x_imm(len, separator.bytes().len());
        self.write_head(f, none, place.fixed(), size, size);
        let bytes = whole_size(f, size);
        self.take(f, bytes);
        fill_in(f, to, content, separator);
        f.jump(done);
        f.place(far);
        self.write_far(f, none, place.fixed(), content);
        f.jump(done);
        f.place(done);
        f.get(result)
    }

    /// Merges the texts of a part of a group into another one, whose three fields are at this address. This starts new blocks.
    pub fn merge(self, f: &mut Builder, part: Var<P>, more: [Var<X>; 3], separator: &ConstantText) {
        let (several, first, done) = (f.label(), f.label(), f.label());
        f.branch_zero(more[2], several);
        let place = f.sub_x_imm(more[2], 1);
        let place = f.variable(place);
        let content = Content::text(f, [more[0], more[1]]);
        self.append(f, part, content, place, separator);
        f.jump(done);
        f.place(several);
        let any = f.orr_x(more[0], more[1]);
        f.branch_zero(any, done);
        self.no_only(f, part, separator);
        let (merged, piece) = f.ldp_x(part, 0);
        let any = f.orr_x(merged, piece);
        f.stp_x(merged, piece, self.next, 0);
        f.branch_zero(any, first);
        f.stp_x(more[0], more[1], self.next, 16);
        let zero = f.constant::<X>(0);
        let zero_p = f.constant::<P>(0);
        let new = f.distance(self.next, zero_p);
        f.stp_x(new, zero, part, 0);
        let size = f.constant::<X>(size_of::<Merged>() as u64);
        self.take(f, size);
        f.jump(done);
        f.place(first);
        f.stp_x(more[0], more[1], part, 0);
        f.place(done);
    }

    fn write_head(self, f: &mut Builder, before: Val<X>, place: Val<X>, len: Val<X>, room: Val<X>) {
        f.stp_x(before, place, self.next, 0);
        f.str_w(len, self.next, offset_of!(Piece, len));
        f.str_w(room, self.next, offset_of!(Piece, room));
    }

    fn write_far(self, f: &mut Builder, before: Val<X>, place: Val<X>, content: Content) {
        let [first, rest] = content.text;
        let [len, room] = [1, 0].map(|number| f.constant::<X>(number));
        self.write_head(f, before, place, len, room);
        let after = f.add_p_imm(self.next, HEAD);
        f.stp_x(first, rest, after, 0);
        f.str_p(self.far, self.next, HEAD + offset_of!(Far, next));
        let head_len = f.constant::<X>(if content.head.is_some() { HEAD_OF_ITEM as u64 } else { 0 });
        f.str_w(head_len, self.next, HEAD + offset_of!(Far, head_len));
        if let Some(head) = content.head {
            f.str_w(head, self.next, HEAD + offset_of!(Far, head));
        }
        let start = f.get(self.next);
        f.set(self.far, start);
        let size = f.constant::<X>(FAR as u64);
        self.take(f, size);
    }
}

/// Of a piece with this much room.
fn whole_size(f: &mut Builder, room: Val<X>) -> Val<X> {
    let bytes = f.add_x_imm(room, HEAD + SLACK + 7);
    let rest = f.constant::<X>(!7);
    f.and_x(bytes, rest)
}

/// Writes something and a separator to this address.
fn fill_in(f: &mut Builder, to: Var<P>, content: Content, separator: &ConstantText) {
    let ([first, rest], len) = (content.text, content.text_len(f));
    let len = f.variable(len);
    if let Some(head) = content.head {
        f.str_w(head, to, 0);
        let after = f.add_p_imm(to, HEAD_OF_ITEM);
        f.set(to, after);
    }
    let (long, after) = (f.label(), f.label());
    f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);
    // The bytes are in the numbers.
    let start = f.lsr_x(first, 32);
    f.str_w(start, to, 0);
    let there = f.add_p_imm(to, 4);
    f.str_x(rest, there, 0);
    f.jump(after);
    f.place(long);
    let from = address(f, rest);
    let bytes = f.ldr_q(from, 0);
    f.str_q(bytes, to, 0);
    f.branch_x_imm(len, Cond::BelowEq, 16, after);
    let (from, there, left) = (f.add_p_imm(from, 16), f.add_p_imm(to, 16), f.sub_x_imm(len, 16));
    copy(f, from, there, left);
    f.jump(after);
    f.place(after);
    let end = f.add_p(to, len);
    write_constant(f, end, separator);
}

fn write_constant(f: &mut Builder, to: Val<P>, text: &ConstantText) {
    for (number, chunk) in text.bytes().chunks(8).enumerate() {
        let bytes = f.constant::<X>(u64::from_le_bytes(from_fn(|i| chunk.get(i).copied().unwrap_or(0))));
        f.str_x(bytes, to, number * 8);
    }
}

/// Turns the two fields of complete groups into the numbers of a text, and sets the one after them to 1 if there is one. That only works if a group has a single
/// piece. The slots of all others are written to a list.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FinishTexts {
    /// How large a slot is, and what's 0 if it's empty.
    size: usize,
    marker: (usize, FieldType),
    /// Where the three fields start.
    at: usize,
    separator: usize,
}

/// Takes the slots, how many there are, and where to write addresses of slots. Returns how many of these there are.
pub type FinishTextsFn = unsafe extern "C" fn(slots: *const u8, count: usize, others: *mut *mut u8) -> usize;

impl FinishTexts {
    pub fn new(layout: &Layout, field: usize, separator: usize) -> FinishTexts {
        let marker = layout.fields[layout.marker];
        FinishTexts { size: layout.size, marker: (marker.offset, marker.ty), at: layout.fields[field].offset, separator }
    }

    pub fn generate(&self) -> Function {
        let mut builder = Builder::new();
        let f = &mut builder;
        let (slot, left, others) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
        let start = f.get(others);
        let first = f.variable(start);
        let (next, skip, other, only_one) = (f.place_here(), f.label(), f.label(), f.label());
        let marker = if let FieldType::Int64 = self.marker.1 { f.ldr_x(slot, self.marker.0) } else { f.ldr_w(slot, self.marker.0) };
        f.branch_zero(marker, skip);
        let part = f.add_bytes(slot, self.at);
        let (merged, piece) = f.ldp_x(part, 0);
        let (merged, piece, only) = (f.variable(merged), f.variable(piece), f.ldr_x(part, offset_of!(Texts, only)));
        f.branch_not_zero(only, only_one);
        let any = f.orr_x(merged, piece);
        f.branch_zero(any, skip);
        f.branch_not_zero(merged, other);
        let at = address(f, piece);
        let (before, room, len) = (f.ldr_x(at, 0), f.ldr_w(at, offset_of!(Piece, room)), f.ldr_w(at, offset_of!(Piece, len)));
        let room = f.variable(room);
        f.branch_not_zero(before, other);
        f.branch_zero(room, other);
        let (len, at) = (f.sub_x_imm(len, self.separator), f.add_p_imm(at, HEAD));
        let [text, rest] = text_at(f, len, at);
        let (part, one) = (f.add_bytes(slot, self.at), f.constant::<X>(1));
        f.stp_x(text, rest, part, 0);
        f.str_x(one, part, 16);
        f.jump(skip);
        f.place(only_one);
        let (part, one) = (f.add_bytes(slot, self.at), f.constant::<X>(1));
        f.str_x(one, part, 16);
        f.jump(skip);
        f.place(other);
        f.str_p(slot, others, 0);
        let after = f.add_p_imm(others, 8);
        f.set(others, after);
        f.jump(skip);
        f.place(skip);
        let after = f.add_bytes(slot, self.size);
        f.set(slot, after);
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, next);
        let bytes = f.distance(others, first);
        let count = f.lsr_x(bytes, 3);
        f.ret(count);
        builder.finish()
    }
}

/// Some bytes that have to be copied. Up to [`TEXT_SLACK`] bytes after them can be read, and replaced where they go.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Copy {
    pub from: *const u8,
    pub to: *mut u8,
    pub len: usize,
}

impl Copy {
    pub const NONE: Copy = Copy { from: null(), to: std::ptr::null_mut(), len: 0 };
}

/// Takes a list, and how many there are. That can't be 0. The one at [`COPIES_AHEAD`] after the last one is also read, but its bytes aren't.
pub type CopyFn = unsafe extern "C" fn(copies: *const Copy, count: usize) -> usize;

/// How far ahead it fetches what comes next.
pub const COPIES_AHEAD: usize = 8;

/// The kernel for [`CopyFn`], for pieces that are mostly short and far from each other.
pub fn copy_pieces() -> Function {
    const _: () = assert!(TEXT_SLACK >= SLACK);
    let mut builder = Builder::new();
    let f = &mut builder;
    let (list, left) = (f.parameter::<P>(), f.parameter::<X>());
    let next = f.place_here();
    let later = f.ldr_p(list, COPIES_AHEAD * size_of::<Copy>());
    f.prefetch(later, 0);
    let (from, to, len) = (f.ldr_p(list, 0), f.ldr_p(list, 8), f.ldr_x(list, 16));
    copy(f, from, to, len);
    let after = f.add_p_imm(list, size_of::<Copy>());
    f.set(list, after);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    builder.finish()
}
