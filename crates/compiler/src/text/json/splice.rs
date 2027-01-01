//! Kernels for [changes](super::change) of JSON. Each one only looks for the places where something changes, and notes which [pieces](super::pieces) of the texts make up the result:
//!
//! ```text
//! jsonb_set('{"a": 1, "b": {"c": [2], "d": 3}, "e": 4}', '{b,c}', '5')
//!
//! {"a": 1, "b": {"c": |     5     |, "d": 3}, "e": 4}
//! ```
//!
//! Paths and keys are read from each row, also if they are constants. So there's one kernel for all of them, and it's never compiled again.
//!
//! What's rare stays with the simple version: keys that have to be escaped or have more than [`LONGEST_KEY`] bytes, keys that come twice, new objects and arrays around a new value,
//! and objects within the second argument of `json_merge_patch`.

use super::{
    Form, JsonChange, Path,
    find::{Goal, Level, MANY, Texts, any_nibbles, first_bits, same_bytes},
    pieces::{LONGEST_PART, Pieces, Sign},
};
use crate::{Bytes, TextWork, text::{TextVars, NewString, length}};
use kernels::generate::lines::json::{nested::skip_spaces_back, tokens::{BLOCK, any, bits, is, load, without_escaped}};
use backend::{B16, Builder, Cond, D, Function, Label, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// The longest key that has a mask in [`Goal::Key`].
const LONGEST_KEY: usize = LONGEST_PART;

/// Of the lists of texts with paths and keys.
const LIST_START: usize = 4;
const LIST_ENTRY: usize = 4;

/// The highest number of a place that the kernel reads.
const MOST_DIGITS: usize = 4;

/// See [`RowFn`](super::super::RowFn). `None` if there's only the simple version.
pub fn kernel(change: JsonChange) -> Option<Function> {
    let mut f = Builder::new();
    let (values, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let (strings, stack) = (f.ldr_p(work, offset_of!(TextWork, strings)), f.ldr_p(work, offset_of!(TextWork, stack)));
    let strings = f.variable(strings);
    let pieces = Pieces::new(&mut f, stack);
    let others = f.add_bytes(stack, Pieces::BYTES);
    let others = f.variable(others);
    let [next, whole, found, write, unusual, done] = from_fn(|_| f.label());
    f.branch_zero(left, done);

    f.place(next);
    let given: Vec<[Var<P>; 2]> = (0..change.texts()).map(|number| {
        let place = f.add_p_imm(values, number * size_of::<Bytes>());
        let (first, rest) = f.ldp_x(place, 0);
        let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: f.variable(place) };
        let start = text.start(&mut f);
        let len = length(&mut f, text.first);
        let end = f.add_p(start, len);
        [start, end].map(|place| f.variable(place))
    }).collect();
    pieces.start(&mut f);
    let [start, end] = given[0];
    let (at, numbers): (Var<P>, [Var<X>; 2]) = (f.variable(start.fixed()), from_fn(|_| f.uninitialized()));
    // There's no such JSON, but it can stand for a null, whose result nobody needs.
    let zero = f.mov_x_imm(0);
    numbers.iter().for_each(|number| f.set(*number, zero));
    let len = f.distance(end, start);
    f.branch_zero(len, write);
    let mut change_of = Change { texts: Texts::within(f, [work, strings, strings, at, end], 0, [unusual, unusual]), pieces, others, change, given: given.clone(), whole, found };
    change_of.texts.skip_spaces();
    change_of.texts.f.set(start, at.fixed());
    match change {
        JsonChange::Without(path) | JsonChange::With { path, .. } => change_of.at_path(path),
        JsonChange::Insert { .. } => change_of.at_path(Path::Texts),
        JsonChange::WithoutKeys => change_of.without_keys(),
        JsonChange::Join | JsonChange::Patch => change_of.joined(),
        JsonChange::WithoutNulls => change_of.without_nulls(),
        JsonChange::Pretty => return None,
    }
    let mut f = change_of.texts.f;

    // Nothing changes, apart from the spaces.
    f.place(whole);
    pieces.start(&mut f);
    pieces.add(&mut f, start.fixed(), end.fixed());
    f.place(found);
    let new = NewString::new(&mut f, strings);
    pieces.put_together(&mut f, new);
    let result = new.finish(&mut f);
    numbers.iter().zip(result).for_each(|(number, result)| f.set(*number, result));
    f.place(write);
    f.stp_x(numbers[0], numbers[1], out, 0);
    for (pointer, by) in [(values, change.texts() * size_of::<Bytes>()), (out, size_of::<Bytes>())] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(unusual);
    f.place(done);
    f.str_p(strings, work, offset_of!(TextWork, strings));
    let left = f.get(left);
    f.ret(left);
    Some(f.finish())
}

struct Change {
    texts: Texts,
    pieces: Pieces,
    /// Room for two times as many [`Entries`] as there can be.
    others: Var<P>,
    change: JsonChange,
    /// Where each text starts and ends.
    given: Vec<[Var<P>; 2]>,
    /// Where to go on if nothing changes, and once all pieces are noted.
    whole: Label,
    found: Label,
}

/// A list of texts, such as a path.
#[derive(Clone, Copy)]
struct List {
    start: Var<P>,
    count: Var<X>,
    /// The number of the current one, and where it starts and ends.
    number: Var<X>,
    from: Var<P>,
    to: Var<P>,
}

impl List {
    /// Before the first one. Goes to `has_nulls` if there are any.
    fn new(f: &mut Builder, start: Var<P>, has_nulls: Label) -> List {
        let count = f.ldr_w(start, 0);
        let count = f.variable(count);
        let most = f.constant::<X>(i32::MAX as u64);
        f.branch_x(count, Cond::Above, most, has_nulls);
        let list = List { start, count, number: f.uninitialized(), from: f.uninitialized(), to: f.uninitialized() };
        list.restart(f);
        list
    }

    fn restart(self, f: &mut Builder) {
        let entries = f.add_p_imm(self.start, LIST_START);
        let bytes = f.add_p_scaled(entries, self.count, LIST_ENTRY.ilog2() as usize);
        f.set(self.to, bytes);
        let zero = f.mov_x_imm(0);
        f.set(self.number, zero);
    }

    /// Goes to the next one, or to `done` after the last one.
    fn next(self, f: &mut Builder, done: Label) {
        f.branch_x(self.number, Cond::AboveEq, self.count, done);
        f.set(self.from, self.to.fixed());
        let entries = f.add_p_imm(self.start, LIST_START);
        let end = f.ldr_w_at(entries, self.number);
        let end = f.add_p(self.start, end);
        f.set(self.to, end);
        let number = f.add_x_imm(self.number, 1);
        f.set(self.number, number);
    }
}

impl Change {
    fn f(&mut self) -> &mut Builder {
        &mut self.texts.f
    }

    fn add(&mut self, from: Var<P>, to: Var<P>) {
        self.pieces.add(&mut self.texts.f, from.fixed(), to.fixed());
    }

    /// Everything from a place on, and nothing else.
    fn end_from(&mut self, from: Var<P>) {
        let end = self.given[0][1];
        self.add(from, end);
        let found = self.found;
        self.f().jump(found);
    }

    /// Goes behind the comma after a value that ends here, or to the bracket.
    fn skip_comma(&mut self) {
        self.texts.skip_spaces();
        let at = self.texts.at;
        let f = self.f();
        let byte = f.ldrb(at, 0);
        let is_comma = f.compare_x_imm(byte, Cond::Eq, b',' as usize);
        let after = f.add_p(at, is_comma);
        f.set(at, after);
    }

    /// Goes to the simple version for keys that are too long, or that could be written with escapes.
    fn check_key(&mut self, from: Var<P>, to: Var<P>) {
        let unusual = self.texts.unusual;
        let f = self.f();
        let len = f.distance(to, from);
        f.branch_x_imm(len, Cond::Above, LONGEST_KEY, unusual);
        let (at, checked) = (f.variable(from.fixed()), f.label());
        let next = f.place_here();
        let bytes = f.ldr_q(at, 0).cast::<B16>();
        let [space, quote, slash, other_slash] = [b' ', b'"', b'\\', b'/'].map(|byte| f.constant::<B16>([byte; 16]));
        let is_control = f.cmhi_16b(space, bytes);
        let hits = [quote, slash, other_slash].into_iter().fold(is_control, |hits, byte| {
            let same = f.cmeq_16b(bytes, byte);
            f.orr(hits, same)
        });
        let left = f.distance(to, at);
        let some = any_nibbles(f, hits, left);
        f.branch_not_zero(some, unusual);
        f.branch_x_imm(left, Cond::BelowEq, 16, checked);
        let after = f.add_p_imm(at, 16);
        f.set(at, after);
        f.jump(next);
        f.place(checked);
    }

    /// Finds the only value with this key in the object that starts here. Returns where the key and the value start, which are null if there's none. After this, `level.place` is the
    /// end of the object.
    fn find_key(&mut self, from: Var<P>, to: Var<P>, level: &Level) -> [Var<P>; 2] {
        let (at, unusual) = (self.texts.at, self.texts.unusual);
        self.texts.go_on(1);
        let f = self.f();
        let len = f.distance(to, from);
        let len = f.variable(len);
        let nothing = f.constant::<P>(0);
        let (key, value) = (f.variable(nothing), f.variable(nothing));
        let zero = f.mov_x_imm(0);
        f.set(level.has_escapes, zero);
        f.set(level.start, at.fixed());
        let [ended, checked] = from_fn(|_| f.label());
        let next_place = self.texts.search(level, Goal::Key(len), ended);
        self.f().branch_x_imm(level.depth, Cond::Ne, 1, next_place);
        self.texts.compare_with(level, from, len, next_place);
        let f = self.f();
        let zero = f.constant::<P>(0);
        let known = f.distance(value, zero);
        f.branch_not_zero(known, unusual);
        f.set(key, level.place.fixed());
        f.set(value, at.fixed());
        f.jump(next_place);

        f.place(ended);
        f.branch_zero(level.has_escapes, checked);
        let missing = std::mem::replace(&mut self.texts.missing, checked);
        self.texts.look_for(level, b"\\u");
        self.texts.missing = missing;
        self.f().place(checked);
        [key, value]
    }

    /// For everything that follows a path. The path comes second, and the new value third.
    fn at_path(&mut self, how: Path) {
        let (at, whole, unusual) = (self.texts.at, self.whole, self.texts.unusual);
        let [in_array, in_object] = from_fn(|_| self.f().label());
        let list = self.given[1][0];
        let path = List::new(self.f(), list, unusual);
        let next_step = self.f().place_here();
        path.next(self.f(), whole);
        let f = self.f();
        let byte = f.ldrb(at, 0);
        f.branch_x_imm(byte, Cond::Eq, b'{' as usize, in_object);
        f.branch_x_imm(byte, Cond::Eq, b'[' as usize, in_array);
        f.jump(whole);

        f.place(in_object);
        if how == Path::Marked {
            self.skip_mark(path, b'[');
        }
        self.check_key(path.from, path.to);
        let level = Level::new(self.f());
        let [key, value] = self.find_key(path.from, path.to, &level);
        let [absent, last] = from_fn(|_| self.f().label());
        let f = self.f();
        let nothing = f.constant::<P>(0);
        let is_there = f.distance(value, nothing);
        f.branch_zero(is_there, absent);
        f.set(at, value.fixed());
        self.texts.skip_spaces();
        self.f().branch_x(path.number, Cond::AboveEq, path.count, last);
        self.f().jump(next_step);
        self.f().place(last);
        self.f().set(value, at.fixed());
        match self.change {
            JsonChange::With { replaces: false, .. } | JsonChange::Insert { .. } => self.f().jump(whole),
            _ => self.replace(key, value),
        }
        self.f().place(absent);
        if self.adds() {
            let is_last = self.f().label();
            self.f().branch_x(path.number, Cond::AboveEq, path.count, is_last);
            // As in DuckDB, there can be new objects and arrays around it.
            self.f().jump(if how == Path::Marked { unusual } else { whole });
            self.f().place(is_last);
            self.add_before(level.place);
            self.pieces.add_sign(&mut self.texts.f, Sign::Quote);
            self.pieces.add_text(&mut self.texts.f, path.from.fixed(), path.to.fixed());
            self.pieces.add_sign(&mut self.texts.f, Sign::EndsKey);
            self.add_new();
            self.end_from(level.place);
        } else {
            self.f().jump(whole);
        }

        self.f().place(in_array);
        if how == Path::Marked {
            self.skip_mark(path, b'.');
        }
        self.at_place(path, how, next_step);
    }

    /// Goes behind the mark of a step, and leaves everything as it is if it's this one, which is about something else.
    fn skip_mark(&mut self, path: List, other: u8) {
        let whole = self.whole;
        let f = self.f();
        let mark = f.ldrb(path.from, 0);
        f.branch_x_imm(mark, Cond::Eq, other as usize, whole);
        let after = f.add_p_imm(path.from, 1);
        f.set(path.from, after);
    }

    /// The new value. In an array or an object, there's a comma before and after it, unless it's at one of its ends.
    fn add_new(&mut self) {
        let [from, to] = self.given[2];
        self.add(from, to);
    }

    /// Everything up to a place in an object or an array, and a comma if there's something before that.
    fn add_before(&mut self, place: Var<P>) {
        let start = self.given[0][0];
        self.add(start, place);
        self.pieces.add_sign(&mut self.texts.f, Sign::Comma);
    }

    /// With another value in place of the one that starts here, or without it. `member` is where its key starts, if it has one.
    fn replace(&mut self, member: Var<P>, value: Var<P>) {
        let (at, start) = (self.texts.at, self.given[0][0]);
        let [_, end] = self.texts.range(Form::Json);
        if let JsonChange::Without(_) = self.change {
            self.f().set(at, end.fixed());
            self.skip_comma();
            self.add(start, member);
            return self.end_from(at);
        }
        self.add(start, value);
        self.add_new();
        self.end_from(end);
    }

    /// Whether there can be a value where there was none.
    fn adds(&self) -> bool {
        matches!(self.change, JsonChange::With { adds: true, .. } | JsonChange::Insert { .. })
    }

    /// The step of a path that's a place in the array that starts here.
    fn at_place(&mut self, path: List, how: Path, next_step: Label) {
        let (at, whole, unusual) = (self.texts.at, self.whole, self.texts.unusual);
        let [is_end, is_number, is_there, last, absent] = from_fn(|_| self.f().label());
        if how == Path::Marked {
            // After the last one.
            let f = self.f();
            let byte = f.ldrb(path.from, 0);
            f.branch_x_imm(byte, Cond::Ne, b'#' as usize, is_number);
            let mark = f.sub_p_imm(path.from, 1);
            let mark = f.ldrb(mark, 0);
            f.branch_x_imm(mark, Cond::Eq, b'[' as usize, is_end);
            f.jump(is_number);
        } else {
            self.f().jump(is_number);
        }
        self.f().place(is_number);
        let place = self.read_place(path);
        self.texts.go_on(1);
        self.texts.skip_spaces();
        let first = self.f().variable(at.fixed());
        let level = Level::new(self.f());
        let [from_start, counted, comes_first, is_empty, new_last] = from_fn(|_| self.f().label());
        let byte = self.f().ldrb(at, 0);
        self.f().branch_x_imm(byte, Cond::Eq, b']' as usize, is_empty);

        // From the end, it's only known where that is after counting all values.
        self.f().branch_x_imm(place, Cond::Ge, 0, from_start);
        self.texts.count_commas(&level, counted);
        let f = self.f();
        f.place(counted);
        let many = f.constant::<X>(MANY + 1);
        let count = f.sub_x(many, level.remaining);
        let from_first = f.add_x(place, count);
        f.set(place, from_first);
        f.set(at, first.fixed());
        f.branch_x_imm(from_first, Cond::Lt, 0, comes_first);

        self.f().place(from_start);
        self.f().branch_zero(place, is_there);
        self.f().set(level.remaining, place.fixed());
        // If the text is broken, and the array never ends.
        let text_end = self.given[0][1];
        self.f().set(level.place, text_end.fixed());
        self.texts.missing = absent;
        self.texts.skip_commas(&level);
        self.texts.missing = unusual;
        self.texts.skip_spaces();

        self.f().place(is_there);
        self.f().branch_x(path.number, Cond::AboveEq, path.count, last);
        self.f().jump(next_step);
        self.f().place(last);
        let value = self.f().variable(at.fixed());
        match self.change {
            JsonChange::With { replaces: false, .. } => self.f().jump(whole),
            JsonChange::Insert { is_after } => {
                if is_after {
                    let [_, end] = self.texts.range(Form::Json);
                    self.f().set(value, end.fixed());
                    self.add_before(value);
                    self.add_new();
                } else {
                    let start = self.given[0][0];
                    self.add(start, value);
                    self.add_new();
                    self.pieces.add_sign(&mut self.texts.f, Sign::Comma);
                }
                self.end_from(value);
            }
            _ => self.replace(value, value),
        }

        // As in DuckDB, a new value has to come right after the last one.
        let end = self.f().uninitialized();
        self.f().place(absent);
        self.f().set(end, level.place.fixed());
        if how == Path::Marked {
            self.f().branch_x_imm(level.remaining, Cond::Ne, 1, whole);
        }
        self.f().jump(new_last);
        self.f().place(is_empty);
        self.f().set(end, at.fixed());
        if how == Path::Marked {
            self.f().branch_not_zero(place, whole);
        }
        self.f().place(new_last);
        if self.adds() {
            let is_new = self.f().label();
            self.f().branch_x(path.number, Cond::AboveEq, path.count, is_new);
            self.f().jump(if how == Path::Marked { unusual } else { whole });
            self.f().place(is_new);
            self.add_before(end);
            self.add_new();
            self.end_from(end);
        } else {
            self.f().jump(whole);
        }
        self.f().place(comes_first);
        if self.adds() && how == Path::Texts {
            let is_new = self.f().label();
            self.f().branch_x(path.number, Cond::AboveEq, path.count, is_new);
            self.f().jump(whole);
            self.f().place(is_new);
            let start = self.given[0][0];
            self.add(start, first);
            self.add_new();
            self.pieces.add_sign(&mut self.texts.f, Sign::Comma);
            self.end_from(first);
        } else {
            self.f().jump(whole);
        }
        self.f().place(is_end);
        // This is always for a new value.
        let to = if self.adds() { unusual } else { whole };
        self.f().jump(to);
    }

    /// The number that the current step is, if it's a small one.
    fn read_place(&mut self, path: List) -> Var<X> {
        let unusual = self.texts.unusual;
        let f = self.f();
        let (at, zero) = (f.variable(path.from.fixed()), f.mov_x_imm(0));
        let number = f.variable(zero);
        let byte = f.ldrb(at, 0);
        let is_negative = f.compare_x_imm(byte, Cond::Eq, b'-' as usize);
        let is_negative = f.variable(is_negative);
        let digits = f.add_p(at, is_negative);
        f.set(at, digits);
        let count = f.distance(path.to, at);
        let before = f.sub_x_imm(count, 1);
        f.branch_x_imm(before, Cond::AboveEq, MOST_DIGITS, unusual);
        let next = f.place_here();
        let byte = f.ldrb(at, 0);
        let digit = f.sub_x_imm(byte, b'0' as usize);
        f.branch_x_imm(digit, Cond::AboveEq, 10, unusual);
        let ten = f.constant::<X>(10);
        let more = f.madd_x(number, ten, digit);
        f.set(number, more);
        let after = f.add_p_imm(at, 1);
        f.set(at, after);
        let left = f.distance(path.to, after);
        f.branch_x_imm(left, Cond::Gt, 0, next);
        // -0 is the first one.
        let zero = f.constant::<X>(0);
        let opposite = f.sub_x(zero, number);
        let signed = f.select_x(is_negative, Cond::Ne, zero, opposite, number.fixed());
        f.set(number, signed);
        number
    }

    /// For everything between these places, goes to the simple version if there's any backslash.
    fn leave_out_escapes(&mut self, from: Var<P>, to: Var<P>) {
        let unusual = self.texts.unusual;
        let f = self.f();
        let (at, done) = (f.variable(from.fixed()), f.label());
        let next = f.place_here();
        let left = f.distance(to, at);
        f.branch_x_imm(left, Cond::Le, 0, done);
        let bytes = load(f, at.fixed());
        let hits = is(f, bytes, b'\\');
        let (hits, inside) = (bits(f, hits), first_bits(f, left));
        let some = f.and_x(hits, inside);
        f.branch_not_zero(some, unusual);
        let after = f.add_p_imm(at, BLOCK);
        f.set(at, after);
        f.jump(next);
        f.place(done);
    }

    /// Goes to the simple version if there are too many pieces.
    fn check_room(&mut self) {
        let (pieces, unusual) = (self.pieces, self.texts.unusual);
        let bytes = pieces.len(self.f());
        self.f().branch_x_imm(bytes, Cond::AboveEq, Pieces::MOST * 16 - 16, unusual);
    }

    /// Without the member or the value that starts at `member`, whose value starts here. What's before that starts at `rest`, which is what's left after this.
    fn leave_out(&mut self, rest: Var<P>, member: Var<P>) {
        let at = self.texts.at;
        self.check_room();
        let [_, end] = self.texts.range(Form::Json);
        self.f().set(at, end.fixed());
        self.skip_comma();
        self.add(rest, member);
        self.f().set(rest, at.fixed());
    }

    /// Jumps to `other` if this isn't one of the texts in a list.
    fn find_in(&mut self, list: List, from: Var<P>, to: Var<P>, other: Label) {
        let f = self.f();
        let len = f.distance(to, from);
        let len = f.variable(len);
        list.restart(f);
        let next = f.place_here();
        list.next(f, other);
        let other_len = f.distance(list.to, list.from);
        f.branch_x(other_len, Cond::Ne, len, next);
        same_bytes(f, from, list.from, len, next);
    }

    /// Without all members of an object with some keys, or without these strings in an array. They come second.
    fn without_keys(&mut self) {
        let (at, start, whole, unusual) = (self.texts.at, self.given[0][0], self.whole, self.texts.unusual);
        let [checked, in_array, in_object, ended, all_done] = from_fn(|_| self.f().label());
        let list = self.given[1][0];
        let keys = List::new(self.f(), list, unusual);
        let next_key = self.f().place_here();
        keys.next(self.f(), checked);
        self.check_key(keys.from, keys.to);
        self.f().jump(next_key);
        self.f().place(checked);
        let rest = self.f().variable(start.fixed());
        let byte = self.f().ldrb(at, 0);
        self.f().branch_x_imm(byte, Cond::Eq, b'{' as usize, in_object);
        self.f().branch_x_imm(byte, Cond::Eq, b'[' as usize, in_array);
        self.f().jump(whole);

        self.f().place(in_object);
        self.texts.go_on(1);
        let level = Level::new(self.f());
        let zero = self.f().mov_x_imm(0);
        self.f().set(level.has_escapes, zero);
        self.f().set(level.start, at.fixed());
        let next_place = self.texts.search(&level, Goal::Strings, ended);
        self.f().branch_x_imm(level.depth, Cond::Ne, 1, next_place);
        self.f().set(at, level.place.fixed());
        self.texts.around = Some(level);
        let [_, key_end] = self.texts.range(Form::Json);
        self.f().set(at, key_end.fixed());
        self.texts.skip_spaces();
        let f = self.f();
        let byte = f.ldrb(at, 0);
        // Others are values.
        f.branch_x_imm(byte, Cond::Ne, b':' as usize, next_place);
        let (from, to) = (f.add_p_imm(level.place, 1), f.sub_p_imm(key_end, 1));
        let (from, to) = (f.variable(from), f.variable(to));
        self.find_in(keys, from, to, next_place);
        self.texts.go_on(1);
        self.texts.skip_spaces();
        self.leave_out(rest, level.place);
        self.texts.around = None;
        self.f().jump(next_place);
        self.f().place(ended);
        self.f().branch_zero(level.has_escapes, all_done);
        self.texts.missing = all_done;
        self.texts.look_for(&level, b"\\u");
        self.texts.missing = unusual;

        self.f().place(in_array);
        self.leave_out_escapes(start, self.given[0][1]);
        self.texts.go_on(1);
        self.texts.skip_spaces();
        let [next_value, stays, after] = from_fn(|_| self.f().label());
        let byte = self.f().ldrb(at, 0);
        self.f().branch_x_imm(byte, Cond::Eq, b']' as usize, whole);
        self.f().place(next_value);
        let value = self.f().variable(at.fixed());
        let byte = self.f().ldrb(at, 0);
        self.f().branch_x_imm(byte, Cond::Ne, b'"' as usize, stays);
        let [_, end] = self.texts.range(Form::Json);
        let f = self.f();
        let (from, to) = (f.add_p_imm(value, 1), f.sub_p_imm(end, 1));
        let (from, to) = (f.variable(from), f.variable(to));
        // Finding the end has moved it.
        f.set(at, value.fixed());
        self.find_in(keys, from, to, stays);
        self.leave_out(rest, value);
        self.f().jump(after);
        self.f().place(stays);
        let [_, end] = self.texts.range(Form::Json);
        self.f().set(at, end.fixed());
        self.skip_comma();
        self.f().place(after);
        self.texts.skip_spaces();
        // Either the bracket, or the next value.
        let f = self.f();
        let byte = f.ldrb(at, 0);
        f.branch_x_imm(byte, Cond::Ne, b']' as usize, next_value);
        f.place(all_done);
        self.end_from(rest);
    }

    /// Without the members of all objects in it that are null.
    fn without_nulls(&mut self) {
        let (at, [start, end], unusual) = (self.texts.at, self.given[0], self.texts.unusual);
        let [next_block, has_slashes, known, finished] = from_fn(|_| self.f().label());
        let f = self.f();
        let zero = f.mov_x_imm(0);
        let (in_string, is_escaped, hits) = (f.variable(zero), f.variable(zero), f.uninitialized());
        let (rest, block, base) = (f.variable(start.fixed()), f.variable(start.fixed()), f.uninitialized());

        f.place(next_block);
        let left = f.distance(end, block);
        f.branch_x_imm(left, Cond::Le, 0, finished);
        let bytes = load(f, block.fixed());
        // Outside of strings, only a null starts with this letter, and no other word has it.
        let [quotes, words] = [b'"', b'n'].map(|byte| {
            let hits = is(f, bytes, byte);
            let hits = bits(f, hits);
            f.variable(hits)
        });
        let slashes = is(f, bytes, b'\\');
        let slashes = any(f, slashes);
        let slashes = f.orr_x(slashes, is_escaped);
        f.branch_not_zero(slashes, has_slashes);
        f.place(known);
        let ones = f.constant::<D>(u64::MAX);
        let odd = f.fmov_d_x(quotes);
        let odd = f.pmull_1q(odd, ones);
        let odd = f.fmov_x_d(odd.cast());
        let in_strings = f.eor_x(odd, in_string);
        let last = f.asr_x(in_strings, 63);
        f.set(in_string, last);
        let left = f.distance(end, block);
        let inside = first_bits(f, left);
        let nulls = f.bic_x(words, in_strings);
        let nulls = f.and_x(nulls, inside);
        f.set(hits, nulls);
        f.set(base, block.fixed());
        let after = f.add_p_imm(block, BLOCK);
        f.set(block, after);

        let next_null = f.place_here();
        f.branch_zero(hits, next_block);
        let first = f.trailing_zeros_x(hits);
        let null = f.add_p(base, first);
        let null = f.variable(null);
        let others = f.sub_x_imm(hits, 1);
        let others = f.and_x(hits, others);
        f.set(hits, others);
        let key = f.variable(null.fixed());
        // In an object, there's a colon before it, and a key before that. The first byte isn't a space, so nothing goes further back than that.
        for (byte, other) in [(b':', next_null), (b'"', unusual)] {
            f.branch_p(key, Cond::Eq, start, next_null);
            let before = f.sub_p_imm(key, 1);
            f.set(key, before);
            skip_spaces_back(f, key);
            let found = f.ldrb(key, 0);
            f.branch_x_imm(found, Cond::Ne, byte as usize, other);
        }
        let next_byte = f.place_here();
        f.branch_p(key, Cond::Eq, start, unusual);
        let before = f.sub_p_imm(key, 1);
        f.set(key, before);
        let byte = f.ldrb(key, 0);
        f.branch_x_imm(byte, Cond::Ne, b'"' as usize, next_byte);
        f.branch_p(key, Cond::Eq, start, unusual);
        let before = f.sub_p_imm(key, 1);
        let byte = f.ldrb(before, 0);
        // It could be a quote in the key.
        f.branch_x_imm(byte, Cond::Eq, b'\\' as usize, unusual);
        f.set(at, null.fixed());
        self.leave_out(rest, key);
        self.f().jump(next_null);

        let f = self.f();
        let was_rare = f.set_rare(true);
        f.place(has_slashes);
        let bytes = load(f, block.fixed());
        let slashes = is(f, bytes, b'\\');
        let slashes = bits(f, slashes);
        let outer = without_escaped(f, quotes.fixed(), slashes, is_escaped);
        f.set(quotes, outer);
        f.jump(known);
        f.set_rare(was_rare);
        f.place(finished);
        self.end_from(rest);
    }

    /// Both values together. Two objects become one, and everything else becomes an array.
    fn joined(&mut self) {
        let (at, [start, end], [second, second_end], unusual, found) = (self.texts.at, self.given[0], self.given[1], self.texts.unusual, self.found);
        let first_end = self.f().variable(end.fixed());
        // From here on, the walk is about the second one.
        let text_end = self.texts.end;
        self.f().set(at, second.fixed());
        self.f().set(text_end, second_end.fixed());
        self.texts.skip_spaces();
        self.f().set(second, at.fixed());
        let [others, are_objects] = from_fn(|_| self.f().label());
        let f = self.f();
        let [first_byte, second_byte] = [start, second].map(|text| f.ldrb(text, 0));
        f.branch_x_imm(second_byte, Cond::Ne, b'{' as usize, others);
        f.branch_x_imm(first_byte, Cond::Eq, b'{' as usize, are_objects);
        if self.change == JsonChange::Patch {
            // What's null in the patch isn't a part of the result either.
            self.f().jump(unusual);
            self.f().place(others);
            self.add(second, second_end);
            self.f().jump(found);
        } else {
            self.f().place(others);
            self.pieces.add_sign(&mut self.texts.f, Sign::OpensArray);
            for (number, [from, to]) in [[start, first_end], [second, second_end]].into_iter().enumerate() {
                if number > 0 {
                    self.pieces.add_sign(&mut self.texts.f, Sign::Comma);
                }
                let f = self.f();
                let (inner, last, added) = (f.variable(from.fixed()), f.variable(to.fixed()), f.label());
                let byte = f.ldrb(from, 0);
                f.branch_x_imm(byte, Cond::Ne, b'[' as usize, added);
                let (inside, before) = (f.add_p_imm(from, 1), f.sub_p_imm(to, 1));
                f.set(inner, inside);
                f.set(last, before);
                skip_spaces_back(f, last);
                f.place(added);
                self.add(inner, last);
            }
            self.pieces.add_sign(&mut self.texts.f, Sign::ClosesArray);
            self.f().jump(found);
        }

        self.f().place(are_objects);
        self.join_objects(first_end);
    }

    fn join_objects(&mut self, first_end: Var<P>) {
        let (at, text_end, start, second_end, unusual) = (self.texts.at, self.texts.end, self.given[0][0], self.given[1][1], self.texts.unusual);
        let (others, is_patch) = (self.others, self.change == JsonChange::Patch);
        let f = self.f();
        let closing = f.sub_p_imm(first_end, 1);
        let closing = f.variable(closing);
        skip_spaces_back(f, closing);
        // Where something is replaced in the first one, in its order: from where to where, and by what. And all members of the second one: the key, and the value if it's new.
        let edits = Entries::new(f, others.fixed());
        let members = f.add_bytes(others, Entries::BYTES);
        let members = Entries::new(f, members);
        let [next_member, absent, go_on, put_together] = from_fn(|_| self.f().label());
        let level = Level::new(self.f());
        self.texts.go_on(1);
        self.texts.skip_spaces();
        let byte = self.f().ldrb(at, 0);
        self.f().branch_x_imm(byte, Cond::Eq, b'}' as usize, put_together);

        self.f().place(next_member);
        let f = self.f();
        let byte = f.ldrb(at, 0);
        f.branch_x_imm(byte, Cond::Ne, b'"' as usize, unusual);
        let bytes = f.distance(members.next, members.first);
        f.branch_x_imm(bytes, Cond::AboveEq, MOST_MEMBERS * ENTRY, unusual);
        let [key, key_end] = self.texts.range(Form::Json);
        self.f().set(at, key_end.fixed());
        self.texts.skip_spaces();
        let byte = self.f().ldrb(at, 0);
        self.f().branch_x_imm(byte, Cond::Ne, b':' as usize, unusual);
        self.texts.go_on(1);
        self.texts.skip_spaces();
        let [value, value_end] = self.texts.range(Form::Json);
        let f = self.f();
        let after = f.variable(value_end.fixed());
        if is_patch {
            let (first, is_simple) = (f.ldrb(value, 0), f.label());
            // Its members would be joined with those of the first one, or lose their nulls.
            f.branch_x_imm(first, Cond::Eq, b'{' as usize, unusual);
            f.branch_x_imm(first, Cond::Ne, b'n' as usize, is_simple);
            f.set(value, value_end.fixed());
            f.place(is_simple);
        }
        let (from, to) = (f.add_p_imm(key, 1), f.sub_p_imm(key_end, 1));
        let (from, to) = (f.variable(from), f.variable(to));
        self.check_key(from, to);
        // If a key comes twice, the first one counts.
        members.each(self.f(), |f, [other, other_end, ..]| {
            let different = f.label();
            let (len, other_len) = (f.distance(to, from), f.distance(other_end, other));
            f.branch_x(len, Cond::Ne, other_len, different);
            let len = f.variable(len);
            same_bytes(f, from, other, len, different);
            f.jump(go_on);
            f.place(different);
        });

        self.f().set(at, start.fixed());
        self.f().set(text_end, first_end.fixed());
        let [old_key, old_value] = self.find_key(from, to, &level);
        let f = self.f();
        let nothing = f.constant::<P>(0);
        let is_there = f.distance(old_value, nothing);
        f.branch_zero(is_there, absent);
        f.set(at, old_value.fixed());
        self.texts.skip_spaces();
        let [old_from, old_to] = self.texts.range(Form::Json);
        if is_patch {
            let is_new = self.f().label();
            let len = self.f().distance(value_end, value);
            self.f().branch_not_zero(len, is_new);
            self.f().set(old_from, old_key.fixed());
            self.f().set(at, old_to.fixed());
            self.skip_comma();
            self.f().set(old_to, at.fixed());
            self.f().place(is_new);
        }
        edits.insert(self.f(), [old_from, old_to, value, value_end]);
        members.push(self.f(), [from, to, value, value]);
        self.f().jump(go_on);
        self.f().place(absent);
        members.push(self.f(), [from, to, value, value_end]);

        self.f().place(go_on);
        self.f().set(at, after.fixed());
        self.f().set(text_end, second_end.fixed());
        self.texts.skip_spaces();
        let byte = self.f().ldrb(at, 0);
        self.f().branch_x_imm(byte, Cond::Ne, b',' as usize, put_together);
        self.texts.go_on(1);
        self.texts.skip_spaces();
        self.f().jump(next_member);

        self.f().place(put_together);
        let (rest, pieces) = (self.f().variable(start.fixed()), self.pieces);
        edits.each(self.f(), |f, [from, to, new, new_end]| {
            pieces.add(f, rest.fixed(), from.fixed());
            pieces.add(f, new.fixed(), new_end.fixed());
            f.set(rest, to.fixed());
        });
        self.add(rest, closing);
        members.each(self.f(), |f, [key, _, value, value_end]| {
            // The others were there before, or are null in a patch.
            let is_known = f.label();
            let len = f.distance(value_end, value);
            f.branch_zero(len, is_known);
            pieces.add_sign(f, Sign::Comma);
            // With its quote.
            let key = f.sub_p_imm(key, 1);
            pieces.add(f, key, value_end.fixed());
            f.place(is_known);
        });
        self.add(closing, first_end);
        let found = self.found;
        self.f().jump(found);
    }
}

/// The most members that the second object can have.
const MOST_MEMBERS: usize = 16;

/// Four places.
const ENTRY: usize = 32;

/// How much memory [`kernel`] needs on its stack.
pub const STACK: usize = Pieces::BYTES + 2 * Entries::BYTES;

type Entry = [Var<P>; 4];

/// Entries in memory.
#[derive(Clone, Copy)]
struct Entries {
    first: Var<P>,
    next: Var<P>,
}

impl Entries {
    const BYTES: usize = (MOST_MEMBERS + 1) * ENTRY;

    fn new(f: &mut Builder, first: Val<P>) -> Entries {
        let first = f.variable(first);
        Entries { first, next: f.variable(first.fixed()) }
    }

    fn load(f: &mut Builder, place: Var<P>) -> Entry {
        let ((a, b), (c, d)) = (f.ldp_p(place, 0), f.ldp_p(place, 16));
        [a, b, c, d].map(|place| f.variable(place))
    }

    fn store(f: &mut Builder, place: Var<P>, [a, b, c, d]: Entry) {
        f.stp_p(a, b, place, 0);
        f.stp_p(c, d, place, 16);
    }

    fn push(self, f: &mut Builder, entry: Entry) {
        Entries::store(f, self.next, entry);
        let next = f.add_p_imm(self.next, ENTRY);
        f.set(self.next, next);
    }

    /// Adds one, so that they are still in the order of their first places.
    fn insert(self, f: &mut Builder, entry: Entry) {
        let (place, found) = (f.variable(self.next.fixed()), f.label());
        let next = f.place_here();
        f.branch_p(place, Cond::Eq, self.first, found);
        let before = f.sub_p_imm(place, ENTRY);
        let before = f.variable(before);
        let other = Entries::load(f, before);
        f.branch_p(other[0], Cond::Below, entry[0], found);
        Entries::store(f, place, other);
        f.set(place, before.fixed());
        f.jump(next);
        f.place(found);
        Entries::store(f, place, entry);
        let next = f.add_p_imm(self.next, ENTRY);
        f.set(self.next, next);
    }

    fn each(self, f: &mut Builder, mut run: impl FnMut(&mut Builder, Entry)) {
        let (place, done) = (f.variable(self.first.fixed()), f.label());
        let next = f.place_here();
        f.branch_p(place, Cond::Eq, self.next, done);
        let entry = Entries::load(f, place);
        run(f, entry);
        let after = f.add_p_imm(place, ENTRY);
        f.set(place, after);
        f.jump(next);
        f.place(done);
    }
}
