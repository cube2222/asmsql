//! Finds out what's in 64 bytes of JSON, and whether it can come in this order.
//!
//! Each byte is one of 8 kinds, which takes three bits. Two tables give these bits for every byte, by its low and its high half.
//! After that, there's one number for each of the bits, and everything else is a matter of combining them, for all 64 bytes at once:
//!
//! ```text
//! {"a": [1, "x]"], "b"  :  true}
//!  "    [   "              t          where a value or a key can start
//!  "    [1  "      "       t          the next byte after a comma, a colon or an opening bracket, apart from spaces
//! ```
//!
//! If both are the same, no comma and no value is missing, and there aren't two in a row. Quotes in strings don't count, and neither
//! does anything else that's in one.

use backend::{B16, Builder, D, Label, P, Val, Var, X};
use std::array::from_fn;

/// How many bytes are looked at together.
pub const BLOCK: usize = 64;

pub type Block = [Val<B16>; BLOCK / 16];

pub fn load(f: &mut Builder, at: Val<P>) -> Block {
    let [(a, b), (c, d)] = [0, 32].map(|from| f.ldp_q(at, from));
    [a, b, c, d].map(|bytes| bytes.cast())
}

/// Where these bytes are the same as this one.
pub fn is(f: &mut Builder, block: Block, byte: u8) -> Block {
    let byte = f.constant::<B16>([byte; 16]);
    block.map(|bytes| f.cmeq_16b(bytes, byte))
}

/// Something other than 0 if any byte of a comparison is a hit.
pub fn any(f: &mut Builder, hits: Block) -> Val<X> {
    let any = hits.into_iter().reduce(|a, b| f.orr(a, b)).unwrap();
    // The sum of both halves is only 0 if they are.
    let any = f.addp_d(any.cast());
    f.fmov_x_d(any)
}

/// A bit for each byte of a comparison.
pub fn bits(f: &mut Builder, hits: Block) -> Val<X> {
    let bits = bits_in_vector(f, hits);
    f.fmov_x_d(bits)
}

/// The backslashes that escape something, given all of them. The others are escaped themselves.
pub fn escapes(f: &mut Builder, slashes: Val<X>) -> Val<X> {
    let even = f.constant::<X>(0x5555_5555_5555_5555);
    // In several in a row, every second one is escaped. So it matters whether the first one has an even place.
    let after = f.lsl_x(slashes, 1);
    let starts = f.bic_x(slashes, after);
    let even_starts = f.and_x(starts, even);
    // Adding 1 to the first one clears all of them, and sets the bit after them.
    let sum = f.add_x(slashes, even_starts);
    let from_even = f.bic_x(slashes, sum);
    let from_odd = f.eor_x(slashes, from_even);
    let (escapes, others) = (f.and_x(from_even, even), f.bic_x(from_odd, even));
    f.orr_x(escapes, others)
}

/// Leaves out the quotes that are escaped. `carry` is 1 if the last byte of the block before escapes the next one.
pub fn without_escaped(f: &mut Builder, quotes: Val<X>, slashes: Val<X>, carry: Var<X>) -> Val<X> {
    let slashes = f.bic_x(slashes, carry);
    let escapes = escapes(f, slashes);
    let escaped = f.lsl_x(escapes, 1);
    let escaped = f.orr_x(escaped, carry);
    let next = f.lsr_x(escapes, 63);
    f.set(carry, next);
    f.bic_x(quotes, escaped)
}

/// The same, but in the lower half of a vector.
fn bits_in_vector(f: &mut Builder, hits: Block) -> Val<D> {
    let bits = f.constant::<B16>(from_fn(|i| 1 << (i % 8)));
    let [a, b, c, d] = hits.map(|hits| f.and(hits, bits));
    let (low, high) = (f.addp_16b(a, b), f.addp_16b(c, d));
    let all = f.addp_16b(low, high);
    f.addp_16b(all, all).cast()
}

/// The kinds of bytes, by their three bits. Everything else has none of them. What's needed most often takes the fewest steps.
const SPACE: u8 = 0b001;
const QUOTE: u8 = 0b010;
const OPENING: u8 = 0b011;
const COMMA: u8 = 0b100;
const CLOSING: u8 = 0b101;
const COLON: u8 = 0b110;
const BREAK: u8 = 0b111;

const KINDS: [(u8, u8); 11] = [
    (b' ', SPACE), (b'\t', SPACE), (b'\r', SPACE), (b'"', QUOTE), (b'\n', BREAK), (b',', COMMA), (b'[', OPENING), (b'{', OPENING), (b']', CLOSING), (b'}', CLOSING),
    (b':', COLON),
];

/// The tables can only find groups of bytes that have all combinations of some low halves with some high ones. So each bit of a kind
/// comes from several groups. The third number of a group has the bits that it's a part of. The last group is for backslashes.
const GROUPS: [(&[u8], &[u8], u8); 8] = [
    (&[0x9, 0xa, 0xd], &[0x0], 0b001),
    (&[0x0], &[0x2], 0b001),
    (&[0xa], &[0x0, 0x3], 0b110),
    (&[0x2], &[0x2], 0b010),
    (&[0xb], &[0x5, 0x7], 0b011),
    (&[0xc], &[0x2], 0b100),
    (&[0xd], &[0x5, 0x7], 0b101),
    (&[0xc], &[0x5], 0),
];

const BACKSLASH: u8 = 1 << 7;

/// By a half of a byte, the groups that it can be in. Both halves together have the ones that the byte is in.
const fn table(is_high: bool) -> [u8; 16] {
    let (mut table, mut group) = ([0; 16], 0);
    while group < GROUPS.len() {
        let halves = if is_high { GROUPS[group].1 } else { GROUPS[group].0 };
        let mut i = 0;
        while i < halves.len() {
            table[halves[i] as usize] |= 1 << group;
            i += 1;
        }
        group += 1;
    }
    table
}

const LOW: [u8; 16] = table(false);
const HIGH: [u8; 16] = table(true);

/// The groups that give one of the three bits.
const fn groups_of(bit: usize) -> u8 {
    let (mut groups, mut group) = (0, 0);
    while group < GROUPS.len() {
        groups |= (GROUPS[group].2 >> bit & 1) << group;
        group += 1;
    }
    groups
}

const _: () = {
    let mut byte = 0;
    while byte < 256 {
        let groups = LOW[byte % 16] & HIGH[byte / 16];
        let kind = (groups & groups_of(0) != 0) as u8 | ((groups & groups_of(1) != 0) as u8) << 1 | ((groups & groups_of(2) != 0) as u8) << 2;
        let (mut expected, mut i) = (0, 0);
        while i < KINDS.len() {
            if KINDS[i].0 as usize == byte {
                expected = KINDS[i].1;
            }
            i += 1;
        }
        assert!(kind == expected);
        assert!((groups & BACKSLASH != 0) == (byte == b'\\' as usize));
        byte += 1;
    }
};

/// Reads one block after the other. This is what it has to remember in between.
#[derive(Clone, Copy)]
pub struct Reader {
    /// All bits are set if the last block ended in a string.
    in_string: Var<X>,
    /// 1 if the next byte is escaped.
    is_escaped: Var<X>,
    /// 1 if a value or a key has to come next.
    wants_value: Var<X>,
    /// 1 if a word could start with the next byte: the last one wasn't a part of a number, or of something like `true`.
    after_other: Var<X>,
    /// Where the code is that skips long texts, and the one for blocks with backslashes.
    is_text: Label,
    has_escapes: Label,
    /// Becomes 1 once there's a backslash, if someone wants to know.
    noted: Option<Var<X>>,
}

/// What a block has, one bit for each byte. Everything but the first three only counts outside of strings.
pub struct Tokens {
    /// Quotes that aren't escaped, and only the first ones of strings.
    pub quotes: Val<X>,
    pub strings: Val<X>,
    /// What's in a string, with the first quote and without the last one.
    pub in_strings: Val<X>,
    /// Line breaks, also if they are in a string.
    pub breaks: Val<X>,
    pub colons: Val<X>,
    /// Commas and brackets that close something.
    pub ends: Val<X>,
    pub opening: Val<X>,
    pub closing: Val<X>,
    /// What comes next after a comma, a colon or an opening bracket.
    pub wanted: Val<X>,
    /// Where something else than a value or a key is wanted, or where one of them isn't.
    pub wrong: Val<X>,
}

impl Reader {
    pub fn new(f: &mut Builder) -> Self {
        let [in_string, is_escaped, wants_value, after_other] = from_fn(|_| f.uninitialized());
        Reader { in_string, is_escaped, wants_value, after_other, is_text: f.label(), has_escapes: f.label(), noted: None }
    }

    /// Sets this to 1 once there's a backslash, also if that's in the middle of a long string.
    pub fn noting_escapes(self, noted: Var<X>) -> Self {
        Reader { noted: Some(noted), ..self }
    }

    /// For another loop that uses the same registers, and forgets what this one knows.
    pub fn another(self, f: &mut Builder) -> Self {
        Reader { is_text: f.label(), has_escapes: f.label(), ..self }
    }

    /// Starts to read after a token.
    pub fn start(&self, f: &mut Builder, wants_value: bool) {
        let (zero, one) = (f.mov_x_imm(0), f.mov_x_imm(1));
        f.set(self.in_string, zero);
        f.set(self.is_escaped, zero);
        f.set(self.after_other, one);
        f.set(self.wants_value, if wants_value { one } else { zero });
    }

    /// Starts to read within a string.
    pub fn start_in_string(&self, f: &mut Builder) {
        self.start(f, false);
        let ones = f.constant::<X>(u64::MAX);
        f.set(self.in_string, ones);
    }

    /// Finds out what a block has, and what's wrong with it. In the middle of a long string, this jumps away.
    ///
    /// The code after this has to be there twice, because blocks with backslashes need more work, and are rare outside of long strings.
    /// The usual one doesn't have `escapes`, and jumps to the other one if it has to.
    pub fn tokens(&self, f: &mut Builder, at: Var<P>, escapes: bool) -> Tokens {
        if escapes {
            f.place(self.has_escapes);
            if let Some(noted) = self.noted {
                let one = f.mov_x_imm(1);
                f.set(noted, one);
            }
        }
        let bytes = load(f, at.fixed());
        let (low, high, half) = (f.constant::<B16>(LOW), f.constant::<B16>(HIGH), f.constant::<B16>([0xf; 16]));
        let groups = bytes.map(|bytes| {
            let (low_half, high_half) = (f.and(bytes, half), f.ushr_16b(bytes, 4));
            let (low, high) = (f.tbl_16b(low, low_half), f.tbl_16b(high, high_half));
            f.and(low, high)
        });
        let backslash = f.constant::<B16>([BACKSLASH; 16]);
        let escaped = if escapes {
            let slashes = groups.map(|groups| f.cmtst_16b(groups, backslash));
            let slashes = bits(f, slashes);
            Some(self.escaped(f, slashes))
        } else {
            let all = groups.into_iter().reduce(|a, b| f.orr(a, b)).unwrap();
            let slashes = f.cmtst_16b(all, backslash);
            let some = f.addp_d(slashes.cast());
            let some = f.fmov_x_d(some);
            let some = f.orr_x(some, self.is_escaped);
            f.branch_not_zero(some, self.has_escapes);
            None
        };
        let [a, b, c] = from_fn(|bit| {
            let wanted = f.constant::<B16>([groups_of(bit); 16]);
            let hits = groups.map(|groups| f.cmtst_16b(groups, wanted));
            bits_in_vector(f, hits)
        });
        // An odd number of quotes up to here means that it's in a string. This takes long, so it doesn't wait for the other registers.
        let quotes = f.bic_q(b.cast::<B16>(), a.cast::<B16>());
        let quotes = f.bic_q(quotes, c.cast::<B16>());
        let quotes = escaped.map_or(quotes, |escaped| {
            let escaped = f.fmov_d_x(escaped);
            f.bic_q(quotes, escaped.cast::<B16>())
        });
        let ones = f.constant::<D>(u64::MAX);
        let odd = f.pmull_1q(quotes.cast(), ones);
        let [a, b, c, quotes, odd] = [a, b, c, quotes.cast(), odd.cast()].map(|bits| f.fmov_x_d(bits));

        let breaks = f.and_x(a, b);
        let breaks = f.and_x(breaks, c);
        let ends = f.orr_x(quotes, breaks);
        let ends = f.orn_x(ends, self.in_string);
        f.branch_zero(ends, self.is_text);

        let in_strings = f.eor_x(odd, self.in_string);
        let last = f.asr_x(in_strings, 63);
        f.set(self.in_string, last);
        let strings = f.and_x(quotes, in_strings);
        let texts = f.orr_x(in_strings, quotes);

        // What isn't of any kind is a part of a word.
        let others = f.orr_x(a, b);
        let others = f.orr_x(others, c);
        let others = f.orr_x(others, texts);
        let after_others = f.add_x_lsl(self.after_other, others, 1);
        let words = f.bic_x(after_others, others);
        let last = f.lsr_x(others, 63);
        f.set(self.after_other, last);

        let [a, b, c] = [a, b, c].map(|bits| f.bic_x(bits, texts));
        let separators = f.bic_x(c, a);
        let colons = f.and_x(separators, b);
        let ends = f.bic_x(c, b);
        let closing = f.and_x(ends, a);
        let others = f.bic_x(a, c);
        let (opening, spaces) = (f.and_x(others, b), f.bic_x(others, b));

        let before = f.orr_x(separators, opening);
        let wanted = next_token(f, before, self.wants_value, spaces);
        let starts = f.orr_x(strings, opening);
        let starts = f.orr_x(starts, words);
        let wrong = f.eor_x(starts, wanted);
        Tokens { quotes, strings, in_strings, breaks, colons, ends, opening, closing, wanted, wrong }
    }

    /// Which bytes are escaped, given all backslashes of a block.
    fn escaped(&self, f: &mut Builder, slashes: Val<X>) -> Val<X> {
        let slashes = f.bic_x(slashes, self.is_escaped);
        let escapes = escapes(f, slashes);
        let escaped = f.add_x_lsl(self.is_escaped, escapes, 1);
        let next = f.lsr_x(escapes, 63);
        f.set(self.is_escaped, next);
        escaped
    }

    /// Has to be called once, for code that's needed rarely. It moves `at` to the next block that isn't only text in the middle of a
    /// string, and goes to `again` or to the code for escapes to read that one.
    pub fn skip_text(&self, f: &mut Builder, at: Var<P>, again: Label) {
        let has_escapes = f.label();
        f.place(self.is_text);
        let from = f.add_p_imm(at, BLOCK);
        f.set(at, from);
        let bytes = load(f, from);
        let [quotes, slashes, breaks] = [b'"', b'\\', b'\n'].map(|byte| is(f, bytes, byte));
        let slashes = any(f, slashes);
        let slashes = f.orr_x(slashes, self.is_escaped);
        let ends = from_fn(|i| f.orr(quotes[i], breaks[i]));
        let ends = any(f, ends);
        f.branch_not_zero(slashes, has_escapes);
        f.branch_zero(ends, self.is_text);
        f.jump(again);

        // Most texts have either none or several, so the rest of this one is read without asking again.
        let next = f.place_here();
        let from = f.add_p_imm(at, BLOCK);
        f.set(at, from);
        f.place(has_escapes);
        let bytes = load(f, at.fixed());
        let [quotes, slashes, breaks] = [b'"', b'\\', b'\n'].map(|byte| is(f, bytes, byte));
        // Escaped quotes don't matter, but every line break ends the line.
        let is_break = any(f, breaks);
        let (quotes, slashes) = (bits(f, quotes), bits(f, slashes));
        let was_escaped = f.get(self.is_escaped);
        let escaped = self.escaped(f, slashes);
        let ends = f.bic_x(quotes, escaped);
        let ends = f.orr_x(ends, is_break);
        f.branch_zero(ends, next);
        f.set(self.is_escaped, was_escaped);
        f.jump(self.has_escapes);
    }
}

/// The next byte after each of these that isn't a space. `carry` is 1 if there was one before this block, and only spaces since.
fn next_token(f: &mut Builder, before: Val<X>, carry: Var<X>, spaces: Val<X>) -> Val<X> {
    let after = f.add_x_lsl(carry, before, 1);
    // Adding 1 to the first of several spaces clears all of them, and sets the bit after them.
    let (next, only_spaces) = f.add_x_carry(after, spaces);
    let last = f.lsr_x(before, 63);
    let last = f.orr_x(last, only_spaces);
    f.set(carry, last);
    f.bic_x(next, spaces)
}
