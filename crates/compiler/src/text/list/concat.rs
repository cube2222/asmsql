//! Puts lists together: two of them for `||`, or the texts of one for `array_to_string`.

use super::{END_WIDTH, START, TextVars, entry_width, look::{Entry, ListVars, add_entries, bit, first_byte, for_each, load}, make::{copy_exactly, finish, header}};
use crate::{ConstantText, Type, decode_text::copy, text::new::NewString};
use backend::{Builder, Cond, P, Val, Var, X};

/// The values of both lists. An empty text is an empty list. This starts new blocks. The new list goes to `strings`, which moves on.
pub fn concat(f: &mut Builder, of: Type, lists: [TextVars; 2], strings: Var<P>) -> [Val<X>; 2] {
    let (width, is_text) = (entry_width(of), of.is_text());
    let lists = lists.map(|list| ListVars::new(f, list));
    let (count, has_nulls) = (f.add_x(lists[0].count, lists[1].count), f.orr_x(lists[0].has_nulls, lists[1].has_nulls));
    let (count, has_nulls) = (f.variable(count), f.variable(has_nulls));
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
    for list in lists {
        write_bits(f, of, list, bits, byte, number);
    }
    f.place(known);

    let len = if is_text {
        let first = first_byte(f, count.fixed(), has_nulls.fixed());
        let end = f.variable(first);
        for list in lists {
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
        }
        end
    } else {
        for list in lists {
            let (from, there, len) = (list.entries(f), f.get(to), f.lsl_x(list.count, width.ilog2() as usize));
            let after = f.add_p(to, len);
            f.set(to, after);
            copy_exactly(f, from, there, len);
        }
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
#[derive(Clone, PartialEq, Eq, Hash)]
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
