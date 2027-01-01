//! Generates Snappy decompressors, and a [compressor](snappy_compressor).
//!
//! Compressed data is a sequence of elements: literals, which are bytes of output, and copies of
//! earlier output. The hard part is that an element's position depends on the size of the one before.
//!
//! This gets around most of that. Before looking at any elements, it works out with SIMD how large an
//! element would be if one started at each byte of a chunk, and from that the size of two in a row.
//! Then a single load is enough to jump ahead by two elements. See
//! `docs/research/20261228-reading-files.md`.

mod compressor;

use backend::{B16, BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
pub use compressor::{CompressFn, CompressorState, SNAPPY_BLOCK, SNAPPY_COMPRESSOR_SLACK, SNAPPY_PLACES, snappy_compressor};
use std::{array::from_fn, mem::offset_of};

/// The decompressors all do the same, but differ in what they are fast for. Elements that they aren't
/// made for take a slower path, and unless those follow a pattern, the CPU doesn't see them coming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Snappy {
    /// Elements of up to 16 bytes.
    Short,
    /// Up to 32 bytes.
    Medium,
    /// Any length.
    Long,
    /// Elements of up to 16 bytes, including copies from less than 16 bytes back. They are common in
    /// sorted columns. The last 16 bytes stay in a register, so that such a copy doesn't have to wait
    /// until they can be loaded again.
    Near,
}

/// Where a decompressor is.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SnappyState {
    pub input: *const u8,
    pub input_end: *const u8,
    /// Must be at least 16 bytes after the start of the output.
    pub output: *mut u8,
    /// [`SNAPPY_SLACK`] more bytes have to be writable.
    pub output_end: *mut u8,
    /// How much input to prepare next. Has to start as [`FIRST_CHUNK`].
    pub chunk: usize,
}

/// Decompresses from one element to another. Returns 0 if less than [`SNAPPY_TAIL`] bytes of input are
/// left, or 1 if the caller has to handle the next element. That includes all with invalid lengths, but
/// offsets aren't checked. It must be possible to read 64 bytes after the input.
pub type SnappyFn = unsafe extern "C" fn(*mut SnappyState, *mut SnappyTables) -> u64;

/// Space that a decompressor needs while it runs.
#[repr(C)]
pub struct SnappyTables {
    sizes: [u8; TABLE],
    pairs: [u8; TABLE],
}

/// How much input to prepare at a time.
const CHUNK: usize = 2048;
/// It starts small, as preparing is a waste if a long literal follows.
pub const FIRST_CHUNK: usize = 256;
/// Longer literals are left to the caller, as `memcpy` is faster.
const LONG_LITERAL: usize = 1024;
/// The most input that an element takes, except for special ones: literals of more than 60 bytes, and
/// copies with an offset of 4 bytes.
const LONGEST: usize = 61;
/// Tables are filled in steps of 64 bytes, and have to go on after the end of the chunk, because its last
/// element can start there.
const TABLE: usize = (CHUNK + LONGEST).next_multiple_of(64);
/// The last element of a chunk that ends this long before the end of the input reads less than 64 bytes
/// after it, and so does filling the tables.
pub const SNAPPY_TAIL: usize = LONGEST + 3;
/// Whether the output has become too long is only checked after a chunk. The most that can come out of
/// one is 64 bytes for every 3, and a literal at the end.
pub const SNAPPY_SLACK: usize = (CHUNK / 3 + 3) * 64 + LONG_LITERAL;

/// What each tag means. Bits 0-15: mask for the two bytes after it, which are part of the offset.
/// 32-47: the rest of the offset, plus one. 56-63: output length.
static TAGS: [u64; 256] = {
    let mut table = [0; 256];
    let mut tag = 0;
    while tag < 256 {
        let long = (tag >> 2) + 1;
        let (len, offset, mask) = match tag & 3 {
            // Pretends to have a large offset.
            0 if long <= 60 => (long, 64, 0),
            1 => ((tag >> 2 & 7) + 4, tag >> 5 << 8, 0xff),
            2 => (long, 0, 0xffff),
            // Special elements have offset 0, and are too long for anything but the slow path.
            _ => (255, 0, 0),
        };
        table[tag as usize] = len << 56 | (offset + 1) << 32 | mask;
        tag += 1;
    }
    table
};

/// For each offset below 16, the positions that repeat that many bytes 64 bytes long.
static REPEAT: [[u8; 64]; 16] = {
    let mut table = [[0; 64]; 16];
    let mut offset = 1;
    while offset < 16 {
        let mut i = 0;
        while i < 64 {
            table[offset][i] = (i % offset) as u8;
            i += 1;
        }
        offset += 1;
    }
    table
};

/// Where the next 16 bytes come from, in the last 16 bytes followed by 16 loaded ones. By the
/// element's offset plus one, up to 17 for everything that isn't near.
static NEAR: [[u8; 16]; 18] = {
    let mut table = [[0; 16]; 18];
    let mut offset = 1;
    while offset <= 16 {
        let mut i = 0;
        while i < 16 {
            table[offset + 1][i] = if offset < 16 { 16 - offset + i % offset } else { 16 + i } as u8;
            i += 1;
        }
        offset += 1;
    }
    table
};

/// Where the new last 16 bytes come from, by the same number and the element's length minus one.
static LAST: [[[u8; 16]; 16]; 18] = {
    let mut table = [[[0; 16]; 16]; 18];
    let mut offset = 2;
    while offset < 18 {
        let mut len = 1;
        while len <= 16 {
            let mut i = 0;
            while i < 16 {
                let from = len + i;
                table[offset][len - 1][i] = if from < 16 { from as u8 } else { NEAR[offset][from - 16] };
                i += 1;
            }
            len += 1;
        }
        offset += 1;
    }
    table
};

const INPUT: usize = offset_of!(SnappyState, input);
const INPUT_END: usize = offset_of!(SnappyState, input_end);
const OUTPUT: usize = offset_of!(SnappyState, output);
const OUTPUT_END: usize = offset_of!(SnappyState, output_end);
const NEXT_CHUNK: usize = offset_of!(SnappyState, chunk);

const fn bits(start: u32, len: u32) -> BitRange {
    BitRange { start, len }
}

/// The bits of a tag that say what kind of element it is. They are 0 for literals.
const KIND: Mask = Mask(bits(0, 2));

struct Generator {
    f: Builder,
    variant: Snappy,
    state: Var<P>,
    /// The start of the chunk, and how far away the current element and the end of the chunk are.
    chunk: Var<P>,
    at: Var<X>,
    stop: Var<X>,
    out: Var<P>,
    sizes: Var<P>,
    pairs: Var<P>,
    /// The last 16 bytes of output, if the variant needs them.
    last: Option<Var<B16>>,
    tags: Val<P>,
}

struct Element {
    /// The tag and the next three bytes.
    word: Val<X>,
    len: Val<X>,
    /// One more than the offset.
    offset: Val<X>,
    /// One byte before the source.
    before: Val<P>,
}

impl Snappy {
    pub const ALL: [Snappy; 4] = [Snappy::Short, Snappy::Medium, Snappy::Long, Snappy::Near];

    /// How many bytes to copy before looking at an element's length.
    fn inline(self) -> usize {
        match self {
            Snappy::Short | Snappy::Near => 16,
            Snappy::Medium => 32,
            Snappy::Long => 64,
        }
    }

    pub fn generate(self) -> Function {
        let mut f = Builder::new();
        let (state, tables) = (f.parameter::<P>(), f.parameter::<P>());
        let (input, out) = (f.ldr_p(state, INPUT), f.ldr_p(state, OUTPUT));
        let zero = f.mov_x_imm(0);
        let pairs = f.add_p_imm(tables, offset_of!(SnappyTables, pairs));
        let mut g = Generator {
            variant: self,
            state,
            chunk: f.variable(input),
            // Starts at the end of an empty chunk.
            at: f.variable(zero),
            stop: f.variable(zero),
            out: f.variable(out),
            sizes: tables,
            pairs: f.variable(pairs),
            last: (self == Snappy::Near).then(|| f.uninitialized()),
            tags: f.constant::<P>(TAGS.as_ptr() as u64),
            f,
        };
        let [next_chunk, any, special, stuck] = from_fn(|_| g.f.label());

        let start = g.f.place_here();
        g.f.branch_x(g.at, Cond::AboveEq, g.stop, next_chunk);
        g.two(any);
        g.f.jump(start);

        g.next_chunk(next_chunk, special, stuck, start);
        g.any(any, special, start);
        g.special(special, stuck, start);
        g.f.place(stuck);
        g.leave(1);
        g.f.finish()
    }
}

impl Generator {
    /// Handles two elements, unless one of them has to go to `slow`.
    fn two(&mut self, slow: Label) {
        let one = self.f.ldrb_at(self.sizes, self.at);
        let two = self.f.ldrb_at(self.pairs, self.at);
        let after = self.f.add_x(self.at, two);
        for last in [false, true] {
            let e = self.element();
            match self.last {
                Some(last) => self.write_near(&e, last, slow),
                None => self.write(&e, slow),
            }
            let next = if last { after } else { self.f.add_x(self.at, one) };
            self.f.set(self.at, next);
            step(&mut self.f, self.out, e.len);
        }
    }

    /// Reads the current element.
    fn element(&mut self) -> Element {
        let f = &mut self.f;
        let word = f.ldr_w_byte(self.chunk, self.at);
        let tag = f.and_x_imm(word, Mask(bits(0, 8)));
        let entry = f.ldr_x_at(self.tags, tag);
        let low = f.and_x_lsr(entry, word, 8);
        let high = f.ubfx_x(entry, bits(32, 16));
        let offset = f.add_x(low, high);
        let len = f.lsr_x(entry, 56);
        let copy = f.sub_p(self.out, offset);
        let literal = f.add_p(self.chunk, self.at);
        let before = f.select_bits_p(word, KIND, copy, literal);
        Element { word, len, offset, before }
    }

    fn write(&mut self, e: &Element, slow: Label) {
        let inline = self.variant.inline();
        self.f.branch_x_imm(e.offset, Cond::Below, 17, slow);
        self.copy(e, inline);
        if inline < 64 {
            self.f.branch_x_imm(e.len, Cond::Above, inline, slow);
        }
    }

    fn write_near(&mut self, e: &Element, last: Var<B16>, slow: Label) {
        let f = &mut self.f;
        f.branch_x_imm(e.len, Cond::Above, 16, slow);
        let near = f.constant::<P>(NEAR.as_ptr() as u64);
        // Lengths start at 1.
        let new_last = f.constant::<P>((LAST.as_ptr() as u64).wrapping_sub(16));
        let far = f.constant::<X>(17);
        let offset = f.select_x(e.offset, Cond::Below, far, e.offset, far);
        // If the loaded bytes aren't needed, take some that nothing has to wait for.
        let before = f.select_p(e.offset, Cond::Below, far, near, e.before);
        let loaded = f.ldur_q(before, 1);
        let pick = f.ldr_q_at(near, offset);
        let at = f.add_x_lsl(e.len, offset, 4);
        let pick_last = f.ldr_q_at(new_last, at);
        let (value, v) = f.tbl_32b_twice(last, loaded.cast(), pick.cast(), pick_last.cast());
        f.str_q(value, self.out, 0);
        f.set(last, v);
    }

    /// The offset must be at least 16.
    fn copy(&mut self, e: &Element, len: usize) {
        // One vector after the other, so that a copy can continue into its own output.
        for i in (0..len).step_by(16) {
            let v = self.f.ldur_q(e.before, i + 1);
            self.f.str_q(v, self.out, i);
        }
    }

    /// Goes on with a chunk that starts at the current element.
    fn next_chunk(&mut self, here: Label, special: Label, stuck: Label, start: Label) {
        let [usual, done] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        f.place(here);
        step(f, self.chunk, self.at);
        let zero = f.mov_x_imm(0);
        f.set(self.at, zero);
        f.set(self.stop, zero);
        let end = f.ldr_p(self.state, OUTPUT_END);
        let room = f.distance(end, self.out);
        f.branch_x_imm(room, Cond::Lt, 0, stuck);
        let end = f.ldr_p(self.state, INPUT_END);
        let left = f.distance(end, self.chunk);
        f.branch_x_imm(left, Cond::Lt, SNAPPY_TAIL + 1, done);
        // A long literal doesn't need the tables. If it's the first element, the chunk stays empty.
        let tag = f.ldrb(self.chunk, 0);
        let kind = f.and_x_imm(tag, KIND);
        f.branch_not_zero(kind, usual);
        f.branch_x_imm(tag, Cond::AboveEq, 60 << 2, special);

        f.place(usual);
        let len = f.ldr_x(self.state, NEXT_CHUNK);
        let end = f.ldr_p(self.state, INPUT_END);
        let left = f.distance(end, self.chunk);
        let left = f.sub_x_imm(left, SNAPPY_TAIL);
        let stop = f.select_x(left, Cond::Below, len, left, len);
        f.set(self.stop, stop);
        let twice = f.lsl_x(len, 1);
        let most = f.mov_x_imm(CHUNK);
        let next = f.select_x(twice, Cond::Below, most, twice, most);
        f.str_x(next, self.state, NEXT_CHUNK);
        self.find_sizes();
        self.add_sizes();
        self.continue_at(start);

        self.f.place(done);
        self.leave(0);
    }

    /// For each position, finds the size of an element that starts there. Special ones get any size.
    fn find_sizes(&mut self) {
        let f = &mut self.f;
        let [one, two, three] = [1, 2, 3].map(|n| f.constant::<B16>([n; 16]));
        let (from, to) = (another(f, self.chunk), another(f, self.sizes));
        let len = f.add_x_imm(self.stop, LONGEST);
        let left = f.variable(len);
        let again = f.place_here();
        let (a, b) = f.ldp_q(from, 0);
        let (c, d) = f.ldp_q(from, 32);
        let [a, b, c, d] = [a, b, c, d].map(|tags| {
            let tags: Val<B16> = tags.cast();
            let kind = f.and::<B16>(tags, three);
            let copy = f.add_16b(kind, one);
            let literal = f.ushr_16b(tags, 2);
            let literal = f.add_16b(literal, two);
            let is_copy = f.cmtst_16b(tags, three);
            f.select::<B16>(is_copy, copy, literal)
        });
        f.stp_q(a, b, to, 0);
        f.stp_q(c, d, to, 32);
        step_imm(f, from, 64);
        step_imm(f, to, 64);
        until_done(f, left, 64, again);
    }

    /// For each position, adds the size of the element that follows.
    fn add_sizes(&mut self) {
        let f = &mut self.f;
        let positions = f.constant::<B16>(from_fn(|i| i as u8));
        let table = f.constant::<B16>([64; 16]);
        let (from, to) = (another(f, self.sizes), another(f, self.pairs));
        let left = another(f, self.stop);
        let again = f.place_here();
        for i in 0..4 {
            let size: Val<B16> = f.ldr_q(from, 0).cast();
            let next = f.add_16b(size, positions);
            let next_size = f.tbl_64b(from, next);
            let beyond = f.sub_16b(next, table);
            let rest = f.ldr_q(from, 64);
            let next_size = f.tbx_16b(next_size, rest.cast(), beyond);
            let both = f.add_16b(size, next_size);
            f.str_q(both, to, i * 16);
            step_imm(f, from, 16);
        }
        step_imm(f, to, 64);
        until_done(f, left, 64, again);
    }

    /// Handles any element, except for special ones.
    fn any(&mut self, here: Label, special: Label, start: Label) {
        let near = self.f.label();
        self.f.place(here);
        let e = self.element();
        self.f.branch_x_imm(e.offset, Cond::Eq, 1, special);
        self.f.branch_x_imm(e.offset, Cond::Below, 17, near);
        self.copy(&e, 64);
        self.advance(&e);
        self.continue_at(start);

        self.f.place(near);
        let e = self.element();
        let f = &mut self.f;
        let bytes = f.ldur_q(e.before, 1);
        let offset = f.sub_x_imm(e.offset, 1);
        let at = f.lsl_x(offset, size_of_val(&REPEAT[0]).ilog2() as usize);
        let repeat = f.constant::<P>(REPEAT.as_ptr() as u64);
        let table = f.add_p(repeat, at);
        for i in (0..64).step_by(16) {
            let pick = f.ldr_q(table, i);
            let v = f.tbl_16b(bytes.cast(), pick.cast());
            f.str_q(v, self.out, i);
        }
        self.advance(&e);
        self.continue_at(start);
    }

    fn advance(&mut self, e: &Element) {
        let size = self.f.ldrb_at(self.sizes, self.at);
        let next = self.f.add_x(self.at, size);
        self.f.set(self.at, next);
        step(&mut self.f, self.out, e.len);
    }

    /// Handles long literals, if their length takes one or two bytes.
    fn special(&mut self, here: Label, stuck: Label, start: Label) {
        self.f.place(here);
        let e = self.element();
        let f = &mut self.f;
        let kind = f.and_x_imm(e.word, KIND);
        f.branch_not_zero(kind, stuck);
        let code = f.ubfx_x(e.word, bits(2, 6));
        let len_bytes = f.sub_x_imm(code, 59);
        f.branch_x_imm(len_bytes, Cond::Above, 2, stuck);
        let short = f.ubfx_x(e.word, bits(8, 8));
        let long = f.ubfx_x(e.word, bits(8, 16));
        let one = f.mov_x_imm(1);
        let len = f.select_x(len_bytes, Cond::Eq, one, short, long);
        let len = f.add_x_imm(len, 1);
        let most = f.mov_x_imm(LONG_LITERAL);
        f.branch_x(len, Cond::Above, most, stuck);

        let from = f.add_p(e.before, len_bytes);
        let from = f.add_p_imm(from, 1);
        let from_end = f.add_p(from, len);
        let input_end = f.ldr_p(self.state, INPUT_END);
        let left = f.distance(input_end, from_end);
        f.branch_x_imm(left, Cond::Lt, 0, stuck);

        // More of them may follow.
        let first = f.mov_x_imm(FIRST_CHUNK);
        f.str_x(first, self.state, NEXT_CHUNK);
        let next = f.distance(from_end, self.chunk);
        f.set(self.at, next);
        let (from, to, left) = (f.variable(from), another(f, self.out), f.variable(len));
        step(f, self.out, len);
        let again = f.place_here();
        let (a, b) = f.ldp_q(from, 0);
        let (c, d) = f.ldp_q(from, 32);
        f.stp_q(a, b, to, 0);
        f.stp_q(c, d, to, 32);
        step_imm(f, from, 64);
        step_imm(f, to, 64);
        until_done(f, left, 64, again);
        self.continue_at(start);
    }

    /// Goes back to the main loop.
    fn continue_at(&mut self, start: Label) {
        if let Some(last) = self.last {
            let from = self.f.sub_p_imm(self.out, 16);
            let v = self.f.ldr_q(from, 0);
            self.f.set(last, v.cast());
        }
        self.f.jump(start);
    }

    fn leave(&mut self, result: usize) {
        let f = &mut self.f;
        let input = f.add_p(self.chunk, self.at);
        f.str_p(input, self.state, INPUT);
        f.str_p(self.out, self.state, OUTPUT);
        let result = f.mov_x_imm(result);
        f.ret(result);
    }
}

fn another<T: backend::Type>(f: &mut Builder, of: Var<T>) -> Var<T> {
    let v = f.get(of);
    f.variable(v)
}

fn step(f: &mut Builder, pointer: Var<P>, by: impl backend::Argument<backend::Index>) {
    let v = f.add_p(pointer, by);
    f.set(pointer, v);
}

fn step_imm(f: &mut Builder, pointer: Var<P>, by: usize) {
    let v = f.add_p_imm(pointer, by);
    f.set(pointer, v);
}

fn until_done(f: &mut Builder, left: Var<X>, by: usize, again: Label) {
    let v = f.sub_x_imm(left, by);
    f.set(left, v);
    f.branch_x_imm(left, Cond::Gt, 0, again);
}
