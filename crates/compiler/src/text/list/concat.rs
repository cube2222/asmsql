//! Puts lists together: two of them for `||`, or the texts of one for `array_to_string`. And the opposite, for `string_to_array`.

use super::{END_WIDTH, HAS_NULLS, START, TextVars, entry_width, look::{Entry, ListVars, add_entries, bit, first_byte, for_each, load}, make::{copy_exactly, finish, header}};
use crate::{ConstantText, Type, decode_text::copy, text::{equals, find::{Needle, each_match}, is_continuation, length, new::NewString, text_at}};
use backend::{Builder, Cond, P, Val, Var, X};

/// The most bytes of two lists together, from how many both have. If only one of them has nulls, there are bits for the values of the other one as well.
pub fn longest(len: usize) -> usize {
    len + len / END_WIDTH / 8 + 2 * START + 1
}

/// The values of both lists. An empty text is an empty list. This starts new blocks. The new list goes to `strings`, which moves on.
pub fn concat(f: &mut Builder, of: Type, lists: [TextVars; 2], strings: Var<P>) -> [Val<X>; 2] {
    let lists = lists.map(|list| ListVars::new(f, list));
    all(f, of, &mut |f, emit| lists.iter().for_each(|list| emit(f, *list)), strings)
}

/// The same for all lists that are the values of another one. Those that are null don't have any. `of` is the type of their own values.
pub fn flat(f: &mut Builder, of: Type, outer: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let outer = ListVars::new(f, outer);
    all(f, of, &mut |f, emit| {
        for_each(f, Type::list(of), outer, &mut |f, _, entry| if let Entry::Bytes { start, .. } = entry {
            let list = ListVars::at(f, start);
            emit(f, list);
        });
    }, strings)
}

/// The values of several lists. `each` emits something for each of them.
fn all(f: &mut Builder, of: Type, each: &mut dyn FnMut(&mut Builder, &mut dyn FnMut(&mut Builder, ListVars)), strings: Var<P>) -> [Val<X>; 2] {
    let (width, is_text) = (entry_width(of), of.is_text());
    let zero = f.mov_x_imm(0);
    let (count, has_nulls) = (f.variable(zero), f.variable(zero));
    each(f, &mut |f, list| {
        let (more, any) = (f.add_x(count, list.count), f.orr_x(has_nulls, list.has_nulls));
        f.set(count, more);
        f.set(has_nulls, any);
    });
    let header = header(f, count.fixed(), has_nulls.fixed());
    f.str_w(header, strings, 0);
    let header = f.variable(header);
    let to = f.add_p_imm(strings, START);
    let bits = add_entries(f, to, count.fixed(), width);
    let (to, bits) = (f.variable(to), f.variable(bits));

    // The bits come first, because copying the bytes of texts writes a bit more than that.
    let known = f.label();
    f.branch_zero(has_nulls, known);
    let zero = f.mov_x_imm(0);
    let (byte, number) = (f.variable(zero), f.variable(zero));
    each(f, &mut |f, list| write_bits(f, of, list, bits, byte, number));
    f.place(known);

    let len = if is_text {
        let first = first_byte(f, count.fixed(), has_nulls.fixed());
        let end = f.variable(first);
        each(f, &mut |f, list| {
            let old_first = list.first_byte(f);
            let distance = f.sub_x(end, old_first);
            let (old_first, distance) = (f.variable(old_first), f.variable(distance));
            let (entries, zero) = (list.entries(f), f.mov_x_imm(0));
            let (entry, left, old_end) = (f.variable(entries), f.get(list.count), f.variable(zero));
            let left = f.variable(left);
            let done = f.label();
            f.branch_zero(left, done);
            let next = f.place_here();
            let this = load(f, of, entry.fixed());
            f.set(old_end, this);
            let new_end = f.add_x(this, distance);
            f.str_w(new_end, to, 0);
            for pointer in [entry, to] {
                let after = f.add_p_imm(pointer, END_WIDTH);
                f.set(pointer, after);
            }
            let fewer = f.sub_x_imm(left, 1);
            f.set(left, fewer);
            f.branch_not_zero(left, next);
            let (from, there, len) = (f.add_p(list.start, old_first), f.add_p(strings, end), f.sub_x(old_end, old_first));
            let after = f.add_x(end, len);
            f.set(end, after);
            copy(f, from, there, len);
            f.place(done);
        });
        end
    } else {
        each(f, &mut |f, list| {
            let (from, there, len) = (list.entries(f), f.get(to), f.lsl_x(list.count, width.ilog2() as usize));
            let after = f.add_p(to, len);
            f.set(to, after);
            copy_exactly(f, from, there, len);
        });
        let after = f.add_x_imm(count, 7);
        let bytes = f.lsr_x(after, 3);
        let bytes = f.mul_x(bytes, has_nulls);
        let entries = f.lsl_x(count, width.ilog2() as usize);
        let len = f.add_x(entries, bytes);
        let len = f.add_x_imm(len, START);
        f.variable(len)
    };
    finish(f, header.fixed(), len.fixed(), strings)
}

/// Goes on with the bits that say which values aren't null. `byte` has the last ones, and `number` is how many there are so far.
fn write_bits(f: &mut Builder, of: Type, list: ListVars, bits: Var<P>, byte: Var<X>, number: Var<X>) {
    let own = list.bits(f, of);
    let (own, zero, done) = (f.variable(own), f.mov_x_imm(0), f.label());
    let at = f.variable(zero);
    f.branch_zero(list.count, done);
    let next = f.place_here();
    let one = f.mov_x_imm(1);
    let is_there = f.variable(one);
    let all_there = f.label();
    f.branch_zero(list.has_nulls, all_there);
    let known = bit(f, own.fixed(), at.fixed());
    f.set(is_there, known);
    f.place(all_there);
    super::make::add_bit(f, bits, byte, number, is_there.fixed());
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::Below, list.count, next);
    f.place(done);
}

/// How the texts of a list become a single one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Joined {
    pub separator: ConstantText,
    /// What stands for null. Otherwise, it's left out together with its separator.
    pub null: Option<ConstantText>,
    /// Whether there are square brackets around it, as lists are printed.
    pub in_brackets: bool,
}

impl Joined {
    /// A simple version, given the texts.
    pub fn apply<'a>(&'a self, texts: impl Iterator<Item = Option<&'a [u8]>>) -> Vec<u8> {
        let texts: Vec<&[u8]> = texts.filter_map(|text| text.or(self.null.as_ref().map(ConstantText::bytes))).collect();
        let all = texts.join(self.separator.bytes());
        if self.in_brackets { [&b"["[..], &all, b"]"].concat() } else { all }
    }

    /// The most bytes, from how many the list has.
    pub fn longest(&self, len: usize) -> usize {
        // Each value takes 4 bytes there, also if it's null.
        len / END_WIDTH * (self.separator.bytes().len() + self.null.as_ref().map_or(0, |null| null.bytes().len())) + len + 2
    }

    pub fn emit(&self, f: &mut Builder, list: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        let list = ListVars::new(f, list);
        let new = NewString::new(f, strings);
        if self.in_brackets {
            new.append_constant(f, &ConstantText::new(b"["));
        }
        let zero = f.mov_x_imm(0);
        let has_some = f.variable(zero);
        let separate = |f: &mut Builder| {
            if self.separator.bytes().is_empty() {
                return;
            }
            let first = f.label();
            f.branch_zero(has_some, first);
            new.append_constant(f, &self.separator);
            f.place(first);
            let one = f.mov_x_imm(1);
            f.set(has_some, one);
        };
        for_each(f, Type::Text, list, &mut |f, _, entry| match (entry, &self.null) {
            (Entry::Null, None) => {}
            (Entry::Null, Some(null)) => {
                separate(f);
                new.append_constant(f, null);
            }
            (Entry::Bytes { start, len }, _) => {
                separate(f);
                new.append(f, start.fixed(), len.fixed());
            }
            (Entry::Number(_), _) => unreachable!("it's a list of texts"),
        });
        if self.in_brackets {
            new.append_constant(f, &ConstantText::new(b"]"));
        }
        new.finish(f)
    }
}

/// Splits a text for `string_to_array`. What this makes becomes a list in the same way as what `array_agg` collects, see [`items`](super::items).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SplitItems {
    /// Without one, every character is a part of its own. If it's empty, there's only one part. An empty text never has any.
    pub separator: Option<ConstantText>,
    /// Parts that are the same as this become null.
    pub null: Option<ConstantText>,
}

impl SplitItems {
    fn simple_parts<'t>(&self, text: &'t [u8]) -> Vec<&'t [u8]> {
        let Some(separator) = self.separator.as_ref().map(ConstantText::bytes) else {
            return text.chunk_by(|_, next| is_continuation(*next)).collect();
        };
        let (mut parts, mut rest) = (vec![], text);
        while !separator.is_empty() && let Some(place) = (0..rest.len()).find(|at| rest[*at..].starts_with(separator)) {
            parts.push(&rest[..place]);
            rest = &rest[place + separator.len()..];
        }
        if !text.is_empty() {
            parts.push(rest);
        }
        parts
    }

    /// A simple version.
    pub fn apply(&self, text: &[u8]) -> Vec<u8> {
        let is_null = |part: &[u8]| self.null.as_ref().is_some_and(|null| null.bytes() == part);
        self.simple_parts(text).into_iter().flat_map(|part| super::item(Type::Text, (!is_null(part)).then_some(super::Item::Bytes(part)))).collect()
    }

    /// The most bytes, from how many the text has.
    pub fn longest(&self, len: usize) -> usize {
        let least = self.separator.as_ref().map_or(1, |separator| separator.bytes().len().max(1));
        len + (len / least + 1) * END_WIDTH
    }

    /// Emits it for a single text. This starts new blocks. The result goes to `strings`, which moves on.
    pub fn emit(&self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        let (start, len) = (text.start(f), length(f, text.first));
        let (start, len, zero) = (f.variable(start), f.variable(len), f.mov_x_imm(0));
        let (new, from, done) = (NewString::new(f, strings), f.variable(zero), f.label());
        f.branch_zero(len, done);
        let Some(separator) = &self.separator else {
            let next = f.place_here();
            let at = f.add_p(start, from);
            // The first byte of a character says how many there are.
            let first = f.ldrb(at, 0);
            let mut to = f.add_x_imm(from, 1);
            for least in [0xc0, 0xe0, 0xf0] {
                let has_more = f.compare_x_imm(first, Cond::AboveEq, least);
                to = f.add_x(to, has_more);
            }
            // Nothing is certain about the last one.
            let to = f.select_x(to, Cond::Below, len, to, len.fixed());
            let to = f.variable(to);
            self.append(f, new, start, from, to.fixed());
            let to = f.get(to);
            f.set(from, to);
            f.branch_x(from, Cond::Below, len, next);
            f.place(done);
            return new.finish(f);
        };
        let needle = Needle::Constant(separator.clone());
        each_match(f, &needle, start, len, |f, place, next| {
            self.append(f, new, start, from, place.fixed());
            let after = f.add_x_imm(place, separator.bytes().len());
            f.set(from, after);
            f.jump(next);
        });
        self.append(f, new, start, from, len.fixed());
        f.place(done);
        new.finish(f)
    }

    /// Appends the part between two places.
    fn append(&self, f: &mut Builder, new: NewString, start: Var<P>, from: Var<X>, to: Val<X>) {
        let (at, len, after) = (f.add_p(start, from), f.sub_x(to, from), f.label());
        let (at, len) = (f.variable(at), f.variable(len));
        if let Some(null) = &self.null {
            let numbers = text_at(f, len.fixed(), at.fixed());
            let [first, rest] = numbers.map(|number| f.variable(number));
            let (is_null, different) = (equals(f, first, rest, null.bytes()), f.label());
            f.branch_zero(is_null, different);
            let head = f.constant::<X>(HAS_NULLS as u64);
            f.str_w(head, new.end, 0);
            let four = f.constant::<X>(END_WIDTH as u64);
            new.skip(f, four);
            f.jump(after);
            f.place(different);
        }
        f.str_w(len, new.end, 0);
        let four = f.constant::<X>(END_WIDTH as u64);
        new.skip(f, four);
        new.append(f, at.fixed(), len.fixed());
        f.place(after);
    }
}
