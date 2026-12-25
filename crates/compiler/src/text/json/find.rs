//! Generates the kernel that finds the value at a path.
//!
//! For each step, it looks at 64 bytes at once. A few numbers say where the quotes and brackets are, and which of them are in strings. So
//! it only has to go through the places that matter for the step:
//!
//! ```text
//! {"id": 5, "text": "{ \"key\" }", "tags": [{"key": 7}], "key": {"x": 1}, "other": 2}
//! ·········································^^·········^^·^··························      for `key`
//! ```
//!
//! These are brackets, and strings that are as long as the key. Brackets say how deep it is, and keys only count in the object itself.
//! For a position in an array, it's commas instead of keys.
//!
//! Nothing is certain about the text. If it isn't JSON, any result is fine, but the kernel never looks further than [`TEXT_SLACK`] bytes
//! after its end. Keys that are written in an unusual way, and strings with something invalid, go to the simple version.
//!
//! [`TEXT_SLACK`]: super::super::TEXT_SLACK

use super::{Form, JsonFunction, MISSING, Step, convert, written};
use crate::{
    Text, TextWork, Type,
    lines::{
        json::{
            self,
            nested::count,
            tokens::{BLOCK, Block, any, bits, is, load, without_escaped},
        },
        others_before,
    },
    text::{TextVars, length, text_at},
};
use backend::{B16, BitRange, Builder, Cond, D, Function, Label, Mask, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of, ops::Range, sync::LazyLock};

/// More than any array has values.
const MANY: u64 = 1 << 62;

/// See [`TextFn`](super::super::TextFn). Stops at a text that it can't do.
pub fn kernel(JsonFunction { path, form }: &JsonFunction) -> Function {
    let mut texts = Texts::new(path);
    let value = match *form {
        Form::Cast(ty) => return convert::kernel(texts, ty, false),
        Form::Only(ty) if ty != Type::Text => return convert::kernel(texts, ty, true),
        Form::Json | Form::Text | Form::Only(_) => texts.value(*form),
        Form::Kind => texts.kind(),
        Form::Length => texts.count_values(),
    };
    texts.write(value);
    texts.into_function()
}

/// A kernel that goes from text to text, and follows a path in each of them.
pub struct Texts {
    pub f: Builder,
    input: Var<P>,
    left: Var<X>,
    out: Var<P>,
    work: Var<P>,
    /// Where new strings go.
    strings: Var<P>,
    /// Where it is in the text: at a value, or at the current 64 bytes.
    pub at: Var<P>,
    pub end: Var<P>,
    /// All bits are set if the last block ended in a string, and 1 if the next byte is escaped.
    in_string: Var<X>,
    is_escaped: Var<X>,
    /// How many brackets are open.
    depth: Var<X>,
    /// What wasn't looked at yet in the current block.
    places: Var<X>,
    /// Where these are in it. First everywhere, and then only outside of strings.
    opening: Var<X>,
    closing: Var<X>,
    quotes: Var<X>,
    /// Keys that could be the right one, or commas.
    others: Var<X>,
    /// How many commas are missing.
    remaining: Var<X>,
    /// Whether there was a backslash since the start of the object.
    has_escapes: Var<X>,
    /// The current place in a block.
    place: Var<P>,
    object: Var<P>,

    /// There's no such value.
    pub missing: Label,
    /// The simple version has to do this text.
    pub unusual: Label,
    next: Label,
    advance: Label,
    done: Label,
}

/// What to look for in an object or an array. Everything ends at the bracket that closes it.
#[derive(Clone, Copy)]
enum Goal<'a> {
    /// As it's written in the text.
    Key(&'a [u8]),
    /// This many of them.
    Comma,
    /// Only the last bracket.
    End,
}

impl Texts {
    /// Starts with the next text, and goes to the value at the path.
    fn new(path: &[Step]) -> Texts {
        let mut f = Builder::new();
        let (input, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
        let strings = f.ldr_p(work, offset_of!(TextWork, strings));
        let strings = f.variable(strings);
        let [missing, unusual, advance, done] = from_fn(|_| f.label());
        f.branch_zero(left, done);

        let next = f.place_here();
        let (first, rest) = f.ldp_x(input, 0);
        let (first, rest) = (f.variable(first), f.variable(rest));
        let start = TextVars { first, rest, place: input }.start(&mut f);
        let len = length(&mut f, first);
        let end = f.add_p(start, len);
        let (at, end) = (f.variable(start), f.variable(end));
        let [in_string, is_escaped, depth, places, others, opening, closing, quotes, remaining, has_escapes]: [Var<X>; 10] = from_fn(|_| f.uninitialized());
        let [place, object]: [Var<P>; 2] = from_fn(|_| f.uninitialized());
        let mut texts = Texts {
            f, input, left, out, work, strings, at, end, in_string, is_escaped, depth, places, others, opening, closing, quotes, remaining, has_escapes, place, object, missing, unusual, next, advance, done,
        };
        for step in path {
            texts.skip_spaces();
            match step {
                Step::Key(key) => texts.enter_object(key),
                Step::Position(position) => texts.enter_array(*position),
            }
        }
        texts.skip_spaces();
        texts
    }

    /// Writes both numbers of a result, and goes on with the next text.
    pub fn write(&mut self, [first, second]: [Val<X>; 2]) {
        self.f.stp_x(first, second, self.out, 0);
        self.f.jump(self.advance);
    }

    pub fn into_function(self) -> Function {
        let Texts { mut f, input, left, out, work, strings, .. } = self;
        f.place(self.advance);
        for pointer in [input, out] {
            let after = f.add_p_imm(pointer, size_of::<Text>());
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, self.next);
        // Also for texts that this can't do. Then there are some left.
        f.place(self.unusual);
        f.str_p(strings, work, offset_of!(TextWork, strings));
        f.place(self.done);
        let result = f.get(left);
        f.ret(result);

        f.place(self.missing);
        let (zero, nowhere) = (f.constant::<X>(0), f.constant::<X>(MISSING));
        f.stp_x(zero, nowhere, out, 0);
        f.jump(self.advance);
        f.finish()
    }

    /// Goes to the next byte that isn't a space, or to `missing` if there's none.
    fn skip_spaces(&mut self) {
        let f = &mut self.f;
        let visible = f.label();
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Above, b' ' as usize, visible);
        let was_rare = f.set_rare(true);
        let next = f.place_here();
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, self.missing);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::BelowEq, b' ' as usize, next);
        f.set_rare(was_rare);
        f.place(visible);
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, self.missing);
    }

    /// Goes from behind the first byte of a value to the next one, if it's this byte.
    fn enter(&mut self, bracket: u8) {
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, bracket as usize, self.missing);
        let inside = f.add_p_imm(self.at, 1);
        f.set(self.at, inside);
    }

    /// Goes to the value of an object with this key.
    fn enter_object(&mut self, key: &str) {
        self.enter(b'{');
        let f = &mut self.f;
        let zero = f.mov_x_imm(0);
        f.set(self.has_escapes, zero);
        f.set(self.object, self.at.fixed());
        let written = written(key);
        let ended = f.label();
        self.search(Goal::Key(&written), ended);

        let f = &mut self.f;
        let found = f.label();
        f.jump(found);
        f.place(ended);
        f.branch_zero(self.has_escapes, self.missing);
        // The only other way to write a character is with `\u`, and `\u0` if it's ASCII. A slash can also have a backslash.
        if key.contains('/') {
            f.jump(self.unusual);
        } else {
            f.set(self.at, self.object.fixed());
            let block = f.place_here();
            let left = f.distance(self.place, self.at);
            f.branch_x_imm(left, Cond::Le, 0, self.missing);
            let hits = b"\\u0"[..if key.is_ascii() { 3 } else { 2 }].iter().enumerate().map(|(i, byte)| {
                let from = f.add_p_imm(self.at, i);
                let bytes = load(f, from);
                is(f, bytes, *byte)
            });
            let hits: Vec<Block> = hits.collect();
            let hits = hits.into_iter().reduce(|a, b| from_fn(|i| f.and(a[i], b[i]))).unwrap();
            let some = any(f, hits);
            f.branch_not_zero(some, self.unusual);
            let after = f.add_p_imm(self.at, BLOCK);
            f.set(self.at, after);
            f.jump(block);
        }
        f.place(found);
    }

    /// Goes to the value of an array at this position.
    fn enter_array(&mut self, position: i64) {
        self.enter(b'[');
        self.skip_spaces();
        let missing = self.missing;
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b']' as usize, missing);
        match position {
            0 => {}
            1.. => {
                let commas = f.constant::<X>(position as u64);
                f.set(self.remaining, commas);
                self.search(Goal::Comma, missing);
            }
            _ => {
                // It counts all values first.
                let (counted, found) = (f.label(), f.label());
                f.set(self.object, self.at.fixed());
                let many = f.constant::<X>(MANY);
                f.set(self.remaining, many);
                self.search(Goal::Comma, counted);
                let f = &mut self.f;
                f.jump(missing);
                f.place(counted);
                f.set(self.at, self.object.fixed());
                let many = f.constant::<X>(MANY);
                let commas = f.sub_x(many, self.remaining);
                // The last one has all commas before it.
                let back = f.constant::<X>(position.unsigned_abs() - 1);
                let before = f.sub_x(commas, back);
                f.set(self.remaining, before);
                f.branch_x_imm(before, Cond::Lt, 0, missing);
                f.branch_zero(self.remaining, found);
                self.search(Goal::Comma, missing);
                self.f.place(found);
            }
        }
    }

    /// Goes through an object or an array from behind its first bracket. If the goal is found, this goes on behind the colon or the comma.
    /// Otherwise, it jumps to `ended`, with `place` as that of the last bracket.
    fn search(&mut self, goal: Goal, ended: Label) {
        let [block, go_on, has_slashes, each, next_place, next_block, candidate, found] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let (zero, one) = (f.mov_x_imm(0), f.mov_x_imm(1));
        f.set(self.in_string, zero);
        f.set(self.is_escaped, zero);
        f.set(self.depth, one);

        f.place(block);
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, self.missing);
        let bytes = load(f, self.at.fixed());
        // The brackets of both kinds only differ in this bit.
        let bit = f.constant::<B16>([b'[' ^ b'{'; 16]);
        let folded = bytes.map(|bytes| f.orr(bytes, bit));
        for (from, byte, to) in [(folded, b'{', self.opening), (folded, b'}', self.closing), (bytes, b'"', self.quotes)] {
            let hits = is(f, from, byte);
            let hits = bits(f, hits);
            f.set(to, hits);
        }
        if let Goal::Comma = goal {
            let hits = is(f, bytes, b',');
            let hits = bits(f, hits);
            f.set(self.others, hits);
        }
        let slashes = is(f, bytes, b'\\');
        let slashes = any(f, slashes);
        let slashes = f.orr_x(slashes, self.is_escaped);
        f.branch_not_zero(slashes, has_slashes);

        f.place(go_on);
        // An odd number of quotes up to here means that it's in a string.
        let ones = f.constant::<D>(u64::MAX);
        let odd = f.fmov_d_x(self.quotes);
        let odd = f.pmull_1q(odd, ones);
        let odd = f.fmov_x_d(odd.cast());
        let in_strings = f.eor_x(odd, self.in_string);
        let last = f.asr_x(in_strings, 63);
        f.set(self.in_string, last);
        // Whatever comes after the end isn't part of it.
        let (left, all) = (f.distance(self.end, self.at), f.constant::<X>(BLOCK as u64));
        let after_end = f.sub_or_zero_x(all, left);
        let ones = f.constant::<X>(u64::MAX);
        let inside = f.lsr_x_by(ones, after_end);
        let outside = f.bic_x(inside, in_strings);
        for of in [self.opening, self.closing] {
            let hits = f.and_x(of, outside);
            f.set(of, hits);
        }
        match goal {
            Goal::Key(key) => {
                let mut keys = f.and_x(self.quotes, in_strings);
                // The next quote has to come right after the key, unless it's in the next block.
                let distance = key.len() + 1;
                if distance < BLOCK {
                    let next = f.lsr_x(self.quotes, distance);
                    let unknown = f.constant::<X>(u64::MAX << (BLOCK - distance));
                    let next = f.orr_x(next, unknown);
                    keys = f.and_x(keys, next);
                }
                let keys = f.and_x(keys, inside);
                f.set(self.others, keys);
            }
            Goal::Comma => {
                let commas = f.and_x(self.others, outside);
                f.set(self.others, commas);
            }
            Goal::End => {}
        }

        // As long as this block can't be the one that matters, only the number of its brackets counts.
        if let Goal::End = goal {
            let closed = count(f, self.closing.fixed());
            f.branch_x(closed, Cond::AboveEq, self.depth, each);
        } else {
            f.branch_x_imm(self.depth, Cond::Eq, 1, each);
            let closed = count(f, self.closing.fixed());
            let closed = f.add_x_imm(closed, 1);
            f.branch_x(closed, Cond::AboveEq, self.depth, each);
        }
        let (opened, closed) = (count(f, self.opening.fixed()), count(f, self.closing.fixed()));
        let deeper = f.add_x(self.depth, opened);
        let deeper = f.sub_x(deeper, closed);
        f.set(self.depth, deeper);
        f.jump(next_block);

        f.place(each);
        let brackets = f.orr_x(self.opening, self.closing);
        if let Goal::End = goal {
            f.set(self.places, brackets);
        } else {
            let all = f.orr_x(brackets, self.others);
            f.set(self.places, all);
        }
        if let Goal::Comma = goal {
            // Without any brackets, there's no need to look at each comma.
            f.branch_not_zero(brackets, next_place);
            let commas = count(f, self.others.fixed());
            f.branch_x(commas, Cond::AboveEq, self.remaining, next_place);
            let fewer = f.sub_x(self.remaining, commas);
            f.set(self.remaining, fewer);
            f.jump(next_block);
        }

        f.place(next_place);
        f.branch_zero(self.places, next_block);
        let first = f.trailing_zeros_x(self.places);
        let place = f.add_p(self.at, first);
        f.set(self.place, place);
        let others = f.sub_x_imm(self.places, 1);
        let others = f.and_x(self.places, others);
        f.set(self.places, others);
        let byte = f.ldrb(place, 0);
        match goal {
            Goal::Key(_) => f.branch_x_imm(byte, Cond::Eq, b'"' as usize, candidate),
            Goal::Comma => f.branch_x_imm(byte, Cond::Eq, b',' as usize, candidate),
            Goal::End => {}
        }
        // This bit is only set in the brackets that open something.
        let opens = f.ubfx_x(byte, BitRange { start: 1, len: 1 });
        let deeper = f.add_x_lsl(self.depth, opens, 1);
        let deeper = f.sub_x_imm(deeper, 1);
        f.set(self.depth, deeper);
        f.branch_not_zero(deeper, next_place);
        f.jump(ended);

        f.place(next_block);
        let after = f.add_p_imm(self.at, BLOCK);
        f.set(self.at, after);
        f.jump(block);

        f.set_rare(true);
        f.place(has_slashes);
        let bytes = load(f, self.at.fixed());
        let slashes = is(f, bytes, b'\\');
        let slashes = bits(f, slashes);
        let quotes = without_escaped(f, self.quotes.fixed(), slashes, self.is_escaped);
        f.set(self.quotes, quotes);
        let one = f.mov_x_imm(1);
        f.set(self.has_escapes, one);
        f.jump(go_on);
        f.set_rare(false);

        f.place(candidate);
        match goal {
            Goal::Key(key) => self.compare_key(key, next_place, found),
            Goal::Comma => {
                f.branch_x_imm(self.depth, Cond::Ne, 1, next_place);
                let fewer = f.sub_x_imm(self.remaining, 1);
                f.set(self.remaining, fewer);
                f.branch_not_zero(fewer, next_place);
            }
            Goal::End => {
                f.jump(self.missing);
            }
        }
        let f = &mut self.f;
        f.place(found);
        let after = f.add_p_imm(self.place, 1);
        f.set(self.at, after);
    }

    /// Goes on if the string at the current place is this key, with `place` as that of the colon after it.
    fn compare_key(&mut self, key: &[u8], other: Label, found: Label) {
        let f = &mut self.f;
        f.branch_x_imm(self.depth, Cond::Ne, 1, other);
        // Both quotes and a colon also have to be there.
        let (left, least) = (f.distance(self.end, self.place), f.constant::<X>(key.len() as u64 + 3));
        f.branch_x(left, Cond::Lt, least, other);
        let different = differs(f, self.place, &[b"\"", key, b"\""].concat());
        f.branch_not_zero(different, other);
        let after = f.add_bytes(self.place, key.len() + 2);
        f.set(self.place, after);
        let byte = f.ldrb(after, 0);
        f.branch_x_imm(byte, Cond::Eq, b':' as usize, found);

        // There can be spaces in between. If it's something else, this isn't a key.
        let was_rare = f.set_rare(true);
        let next = f.place_here();
        let left = f.distance(self.end, self.place);
        f.branch_x_imm(left, Cond::Le, 0, self.missing);
        let byte = f.ldrb(self.place, 0);
        f.branch_x_imm(byte, Cond::Eq, b':' as usize, found);
        f.branch_x_imm(byte, Cond::Above, b' ' as usize, other);
        let after = f.add_p_imm(self.place, 1);
        f.set(self.place, after);
        f.jump(next);
        f.set_rare(was_rare);
    }

    /// Both numbers of the value that starts here, as text.
    fn value(&mut self, form: Form) -> [Val<X>; 2] {
        let [is_string, write] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let (from, to): (Var<P>, Var<P>) = (f.variable(self.at.fixed()), f.uninitialized());
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b'"' as usize, is_string);
        if let Form::Only(_) = form {
            f.jump(self.missing);
        } else {
            self.other_value(byte, form, [from, to], write);
        }
        self.f.place(is_string);
        self.string(form == Form::Json, [from, to]);
        let f = &mut self.f;
        f.place(write);
        let len = f.distance(to, from);
        text_at(f, len, from.fixed())
    }

    /// Finds the end of a value that isn't a string, given its first byte.
    fn other_value(&mut self, byte: Val<X>, form: Form, [from, to]: [Var<P>; 2], write: Label) {
        let [is_nested, found, ended] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let bit = f.constant::<X>((b'[' ^ b'{') as u64);
        let folded = f.orr_x(byte, bit);
        f.branch_x_imm(folded, Cond::Eq, b'{' as usize, is_nested);

        // A number or a word ends before a comma, a closing bracket or a space.
        let next = f.place_here();
        let bytes = f.ldr_q(self.at, 0).cast();
        let [bit, visible, comma, closing] = [b'[' ^ b'{', b' ' + 1, b',', b'}'].map(|byte| f.constant::<B16>([byte; 16]));
        let folded = f.orr(bytes, bit);
        let (spaces, commas, closings) = (f.cmhi_16b(visible, bytes), f.cmeq_16b(bytes, comma), f.cmeq_16b(folded, closing));
        let ends: Val<B16> = f.orr(spaces, commas);
        let ends: Val<B16> = f.orr(ends, closings);
        let ends = f.shrn_8b(ends.cast(), 4);
        let ends = f.fmov_x_d(ends);
        f.set(self.places, ends);
        f.branch_not_zero(ends, found);
        let after = f.add_p_imm(self.at, 16);
        f.set(self.at, after);
        let left = f.distance(self.end, after);
        f.branch_x_imm(left, Cond::Gt, 0, next);
        f.place(found);
        // Without an end, this is at least the one of the text.
        let first = f.trailing_zeros_x(self.places);
        let first = f.lsr_x(first, 2);
        let left = f.distance(self.end, self.at);
        let first = f.select_x(first, Cond::Lt, left, first, left);
        let end = f.add_p(self.at, first);
        f.set(to, end);
        let len = f.distance(end, from);
        f.branch_zero(len, self.missing);
        if form == Form::Text {
            let (word, null) = (f.ldur_w(from, 0), f.constant::<X>(u32::from_le_bytes(*b"null") as u64));
            f.branch_x(word, Cond::Eq, null, self.missing);
        }
        f.jump(write);

        f.place(is_nested);
        let inside = f.add_p_imm(self.at, 1);
        f.set(self.at, inside);
        self.search(Goal::End, ended);
        let f = &mut self.f;
        f.jump(self.missing);
        f.place(ended);
        let end = f.add_p_imm(self.place, 1);
        f.set(to, end);
        f.jump(write);
    }

    /// Finds the end of a string. Without its quotes, it's what it stands for, which can be a new string.
    fn string(&mut self, has_quotes: bool, [from, to]: [Var<P>; 2]) {
        let [ended, escaped, found, done] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let inside = f.add_p_imm(self.at, 1);
        f.set(self.at, inside);
        if !has_quotes {
            f.set(from, inside);
        }
        let next = f.place_here();
        let bytes = load(f, self.at.fixed());
        let (quotes, slashes) = (is(f, bytes, b'"'), is(f, bytes, b'\\'));
        let ends = from_fn(|i| f.orr(quotes[i], slashes[i]));
        let ends = bits(f, ends);
        f.set(self.places, ends);
        f.branch_not_zero(ends, ended);
        let after = f.add_p_imm(self.at, BLOCK);
        f.set(self.at, after);
        let left = f.distance(self.end, after);
        f.branch_x_imm(left, Cond::Gt, 0, next);
        f.jump(self.missing);
        f.place(ended);
        let first = f.trailing_zeros_x(self.places);
        let end = f.add_p(self.at, first);
        let left = f.distance(self.end, end);
        f.branch_x_imm(left, Cond::Le, 0, self.missing);
        let byte = f.ldrb(end, 0);
        let after = f.add_p_imm(end, has_quotes as usize);
        f.set(to, after);
        f.branch_x_imm(byte, Cond::Eq, b'"' as usize, done);

        // Where it really ends, starting with the block that has the first backslash.
        let zero = f.mov_x_imm(0);
        f.set(self.is_escaped, zero);
        f.place(escaped);
        let bytes = load(f, self.at.fixed());
        let (quotes, slashes) = (is(f, bytes, b'"'), is(f, bytes, b'\\'));
        let (quotes, slashes) = (bits(f, quotes), bits(f, slashes));
        let quotes = without_escaped(f, quotes, slashes, self.is_escaped);
        f.set(self.places, quotes);
        f.branch_not_zero(quotes, found);
        let after = f.add_p_imm(self.at, BLOCK);
        f.set(self.at, after);
        let left = f.distance(self.end, after);
        f.branch_x_imm(left, Cond::Gt, 0, escaped);
        f.jump(self.missing);
        f.place(found);
        let first = f.trailing_zeros_x(self.places);
        let end = f.add_p(self.at, first);
        let left = f.distance(self.end, end);
        f.branch_x_imm(left, Cond::Le, 0, self.missing);
        if has_quotes {
            let after = f.add_p_imm(end, 1);
            f.set(to, after);
        } else {
            // Now it's certain that there's a last quote.
            f.set(self.place, end);
            f.set(self.at, from.fixed());
            f.set(to, self.strings.fixed());
            json::unescape_string(f, false, self.at, to, self.unusual);
            let left = f.distance(self.place, self.at);
            f.branch_not_zero(left, self.unusual);
            f.set(from, self.strings.fixed());
            f.set(self.strings, to.fixed());
        }
        f.place(done);
    }

    /// How many values the array that starts here has, or 0 if it's something else.
    fn count_values(&mut self) -> [Val<X>; 2] {
        let [write, ended] = from_fn(|_| self.f.label());
        let f = &mut self.f;
        let zero = f.mov_x_imm(0);
        let count = f.variable(zero);
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, b'[' as usize, write);
        let inside = f.add_p_imm(self.at, 1);
        f.set(self.at, inside);
        self.skip_spaces();
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b']' as usize, write);
        let many = f.constant::<X>(MANY);
        f.set(self.remaining, many);
        self.search(Goal::Comma, ended);
        let f = &mut self.f;
        f.jump(self.missing);
        f.place(ended);
        let many = f.constant::<X>(MANY + 1);
        let values = f.sub_x(many, self.remaining);
        f.set(count, values);
        f.place(write);
        [f.get(count), f.mov_x_imm(0)]
    }

    /// The name of the kind of value that starts here.
    fn kind(&mut self) -> [Val<X>; 2] {
        let write = self.f.label();
        let f = &mut self.f;
        let kinds = f.constant::<P>(KIND_OF.as_ptr() as u64);
        let byte = f.ldrb(self.at, 0);
        let kind = f.ldrb_at(kinds, byte);
        let kind = f.variable(kind);
        f.branch_zero(kind, self.missing);
        f.branch_x_imm(kind, Cond::Below, NEGATIVE as usize, write);

        // A number with a point or an exponent is a float, and so is one that doesn't fit in 64 bits, but that isn't usual.
        let is_negative = f.compare_x_imm(byte, Cond::Eq, b'-' as usize);
        let start = f.add_p(self.at, is_negative);
        let (bytes, zeros) = (f.ldr_q(start, 0), f.constant::<B16>([b'0'; 16]));
        let digits = f.sub_16b(bytes.cast(), zeros);
        let others = others_before(f, digits, self.end, start, 0);
        f.branch_zero(others, self.unusual);
        let count = f.trailing_zeros_x(others);
        let count = f.lsr_x(count, 2);
        let (after, bit) = (f.ldrb_at(start, count), f.constant::<X>(0x20));
        let small = f.orr_x(after, bit);
        let (is_point, is_exponent) = (f.compare_x_imm(after, Cond::Eq, b'.' as usize), f.compare_x_imm(small, Cond::Eq, b'e' as usize));
        let is_float = f.orr_x(is_point, is_exponent);
        let left = f.distance(self.end, start);
        let is_inside = f.compare_x(count, Cond::Below, left);
        let is_float = f.and_x(is_float, is_inside);
        let (zero, float) = (f.constant::<X>(0), f.constant::<X>(FLOAT));
        let kind_of_number = f.select_x(is_float, Cond::Ne, zero, float, kind.fixed());
        f.set(kind, kind_of_number);
        f.place(write);
        let names = f.constant::<P>(KINDS.as_ptr() as u64);
        let name = f.add_p_scaled(names, kind, 4);
        let (first, rest) = f.ldp_x(name, 0);
        [first, rest]
    }
}

/// The kinds of values, by their first byte. They are the numbers of their names in [`KINDS`].
static KIND_OF: [u8; 256] = {
    let mut table = [0; 256];
    let kinds = [(b'n', 1), (b't', 2), (b'f', 2), (b'"', 3), (b'[', 4), (b'{', 5), (b'-', NEGATIVE)];
    let mut i = 0;
    while i < kinds.len() {
        table[kinds[i].0 as usize] = kinds[i].1;
        i += 1;
    }
    let mut digit = b'0';
    while digit <= b'9' {
        table[digit as usize] = NUMBER;
        digit += 1;
    }
    table
};
const NEGATIVE: u8 = 6;
const NUMBER: u8 = 7;

/// Names of types in DuckDB. All of them are short enough to be part of the two numbers of a text.
static KINDS: LazyLock<[Text; 9]> = LazyLock::new(|| ["", "NULL", "BOOLEAN", "VARCHAR", "ARRAY", "OBJECT", "BIGINT", "UBIGINT", "DOUBLE"].map(|name| Text::new(name.as_bytes())));
const FLOAT: u64 = 8;

/// What the kernel for [`Form::Kind`] reads.
pub fn memory() -> Vec<Range<usize>> {
    let (kinds, names) = (KIND_OF.as_ptr_range(), KINDS.as_ptr_range());
    vec![kinds.start as usize..kinds.end as usize, names.start as usize..names.end as usize]
}

/// Not 0 if these bytes aren't at a place. There are at least two of them.
fn differs(f: &mut Builder, place: Var<P>, wanted: &[u8]) -> Val<X> {
    let word = |from: usize, len: usize| wanted[from..from + len].iter().rev().fold(0, |word, byte| word << 8 | *byte as u64);
    let len = wanted.len();
    if len <= 8 {
        let bytes = f.ldur_x(place, 0);
        let same = f.constant::<X>(word(0, len));
        let different = f.eor_x(bytes, same);
        return if len == 8 { different } else { f.and_x_imm(different, Mask(BitRange { start: 0, len: 8 * len as u32 })) };
    }
    // The last ones overlap with those before.
    if len <= 16 {
        let [a, b] = [0, len - 8].map(|from| {
            let (bytes, same) = (f.ldur_x(place, from), f.constant::<X>(word(from, 8)));
            f.eor_x(bytes, same)
        });
        return f.orr_x(a, b);
    }
    let mut all: Option<Val<B16>> = None;
    for from in (0..len - 16).step_by(16).chain([len - 16]) {
        let at = f.add_bytes(place, from);
        let (bytes, same) = (f.ldr_q(at, 0), f.constant::<B16>(from_fn(|i| wanted[from + i])));
        let bits = f.eor(bytes.cast(), same);
        all = Some(all.map_or(bits, |all| f.orr(all, bits)));
    }
    any_bits(f, all.expect("it isn't empty"))
}

fn any_bits(f: &mut Builder, bytes: Val<B16>) -> Val<X> {
    let (low, high) = (f.fmov_x_d(bytes.cast()), f.umov_x_high(bytes.cast()));
    f.orr_x(low, high)
}
