//! `upper`, `lower` and `strip_accents`. Each character is changed on its own, so a string never has more of them than before, but it can have more
//! bytes.
//!
//! ASCII only takes flipping a bit in some of the bytes, 16 at a time. All other characters are looked up:
//!
//! ```text
//! number of the character → its first bits choose a page → its last 6 bits an entry → which bits of its bytes are different
//! ```

use super::{Bytes, SHORT_TEXT, TextWork, WorkSize, address, length, like::lower, regex::parse::{Set, unicode}, text_at};
use crate::generate::first_bytes;
use backend::{B16, BitRange, Builder, Cond, D2, Function, P, Q, Val, Var, X};
use std::{collections::{BTreeMap, BTreeSet}, mem::offset_of, ops::Range, sync::LazyLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Case {
    Upper,
    Lower,
    /// Letters without their accents, such as `e` for `é`. What's an accent on its own is left out.
    WithoutAccents,
}

/// Letters, each of them with all characters that are the same with one or more accents, by the canonical decomposition of Unicode 16.0.
const ACCENTS: &str = include_str!("accents.txt");

/// No character after this one has another case, or an accent. Only some that choose between forms of others are later, and stay.
pub const LAST: u32 = 0x1ffff;

/// All characters that have another case are in here, in steps of 64. Going through every character to find them would take longer than most queries.
const WITH_CASES: [Range<u32>; 23] = [
    0x40..0x2c0, 0x340..0x5c0, 0x1080..0x1100, 0x1380..0x1400, 0x1c80..0x1cc0, 0x1d40..0x1dc0, 0x1e00..0x2000, 0x2100..0x21c0, 0x2480..0x2500, 0x2c00..0x2d40, 0xa640..0xa6c0, 0xa700..0xa800,
    0xab40..0xabc0, 0xfb00..0xfb40, 0xff00..0xff80, 0x10400..0x10500, 0x10540..0x105c0, 0x10c80..0x10d00, 0x10d40..0x10dc0, 0x11880..0x11900, 0x16e40..0x16f00, 0x1df40..0x1dfc0, 0x1e900..0x1e980,
];

/// All characters that have another case, and a few others.
pub fn with_cases() -> impl Iterator<Item = char> {
    WITH_CASES.into_iter().flatten().filter_map(char::from_u32)
}

/// How much can be written after the last new string.
const SLACK: usize = 64;

impl Case {
    pub fn change(self, char: char) -> char {
        self.changed(char).unwrap_or(char)
    }

    /// `None` if nothing takes its place.
    fn changed(self, char: char) -> Option<char> {
        match self {
            Case::Upper => Some(upper(char)),
            Case::Lower => Some(lower(char)),
            Case::WithoutAccents if MARKS.contains(char as u32) && char as u32 <= LAST => None,
            Case::WithoutAccents => Some(LETTERS.get(&char).copied().unwrap_or(char)),
        }
    }

    /// A simple version, for tests and constants.
    pub fn apply(self, text: &[u8]) -> Vec<u8> {
        text.utf8_chunks().flat_map(|chunk| [chunk.valid().chars().filter_map(|char| self.changed(char)).collect::<String>().into_bytes(), chunk.invalid().to_vec()].concat()).collect()
    }

    pub fn work_size(self, lens: impl Iterator<Item = usize>) -> WorkSize {
        // If the last character isn't complete, it takes up to 4 bytes.
        WorkSize { strings: lens.map(|len| len + len / 2 + 4).sum::<usize>() + SLACK, ..WorkSize::default() }
    }

    pub fn table(self) -> &'static Table {
        &TABLES[self as usize]
    }

    /// The memory that the kernel reads apart from its input.
    pub fn memory(self) -> Vec<Range<usize>> {
        fn range<T>(all: &[T]) -> Range<usize> {
            let range = all.as_ptr_range();
            range.start as usize..range.end as usize
        }
        let Table { pages, entries } = self.table();
        vec![range(pages), range(entries)]
    }
}

fn upper(char: char) -> char {
    let mut upper = char.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(upper), None) => upper,
        // Such as `SS` for `ß`. There can still be a single character whose lowercase is this one, here `ẞ`.
        _ => UNUSUAL.get(&char).copied().unwrap_or(char),
    }
}

/// What's on its own if it isn't a part of a letter.
static MARKS: LazyLock<Set> = LazyLock::new(|| unicode(r"\p{M}").expect("it exists"));

/// The letter without accents, for each one that has some.
static LETTERS: LazyLock<BTreeMap<char, char>> = LazyLock::new(|| {
    ACCENTS.split_whitespace().flat_map(|letters| letters.chars().skip(1).map(|char| (char, letters.chars().next().expect("there are several")))).collect()
});

/// The uppercase of characters where Rust knows more than one.
static UNUSUAL: LazyLock<BTreeMap<char, char>> = LazyLock::new(|| {
    let all = with_cases().filter(|upper| lower(*upper) != *upper);
    all.map(|upper| (lower(upper), upper)).filter(|(lower, _)| lower.to_uppercase().count() > 1).collect()
});

pub struct Table {
    /// By the number of a character without its last 6 bits.
    pub pages: Vec<u16>,
    /// With 64 of them in each page.
    pub entries: Vec<u32>,
}

static TABLES: [LazyLock<Table>; 3] = [LazyLock::new(|| Table::new(Case::Upper)), LazyLock::new(|| Table::new(Case::Lower)), LazyLock::new(|| Table::new(Case::WithoutAccents))];

impl Table {
    fn new(case: Case) -> Table {
        let bytes = |char: char| {
            let mut bytes = [0; 4];
            char.encode_utf8(&mut bytes);
            u32::from_le_bytes(bytes)
        };
        let entry = |number: u32| char::from_u32(number).map_or(0, |char| bytes(char) ^ case.changed(char).map_or(0, bytes));
        let of_chars = |chars: &mut dyn Iterator<Item = char>| chars.map(|char| char as u32 >> 6).collect::<BTreeSet<u32>>();
        let with_changes = match case {
            Case::Upper | Case::Lower => of_chars(&mut with_cases()),
            Case::WithoutAccents => {
                let marks = MARKS.0.iter().filter(|(from, _)| *from <= LAST).flat_map(|(from, to)| from >> 6..=(*to).min(LAST) >> 6);
                of_chars(&mut LETTERS.keys().copied()).into_iter().chain(marks).collect()
            }
        };
        // The first page is for all without any changes. Everything after the last one is on its page, which has none either.
        let mut table = Table { pages: vec![0; (LAST >> 6) as usize + 1], entries: vec![0; 64] };
        for page in with_changes {
            let entries: Vec<u32> = (0..64).map(|last| entry(page << 6 | last)).collect();
            let known = table.entries.chunks_exact(64).position(|known| *known == entries);
            table.pages[page as usize] = known.unwrap_or(table.entries.len() / 64) as u16;
            if known.is_none() {
                table.entries.extend(entries);
            }
        }
        table
    }
}

/// Changes the letters among some bytes, as far as they are ASCII.
fn change_ascii(f: &mut Builder, case: Case, bytes: Val<B16>) -> Val<B16> {
    if case == Case::WithoutAccents {
        return bytes;
    }
    let (first, last) = if case == Case::Upper { (b'a', b'z') } else { (b'A', b'Z') };
    let (before, size) = (f.constant::<B16>([first; 16]), f.constant::<B16>([last - first + 1; 16]));
    let distance = f.sub_16b(bytes, before);
    let is_letter = f.cmhi_16b(size, distance);
    let bit = f.constant::<B16>([0x20; 16]);
    let bits = f.and::<B16>(is_letter, bit);
    f.eor(bytes, bits)
}

/// Not 0 if any of the bytes isn't ASCII.
fn any_others(f: &mut Builder, bytes: Val<B16>) -> Val<X> {
    let bits = f.constant::<B16>([0x80; 16]);
    let bits = f.and::<B16>(bytes, bits);
    let halves = [f.fmov_x_d(bits.cast()), f.umov_x_high(bits.cast::<D2>())];
    f.orr_x(halves[0], halves[1])
}

/// See [`TextFn`](super::TextFn).
pub fn kernel(case: Case) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (input, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let strings = f.ldr_p(work, offset_of!(TextWork, strings));
    let strings = f.variable(strings);
    let end = f.label();
    f.branch_zero(left, end);
    let next = f.place_here();
    let (long, others, done) = (f.label(), f.label(), f.label());
    let (first, rest) = f.ldp_x(input, 0);
    let (first, rest) = (f.variable(first), f.variable(rest));
    let len = length(f, first);
    let len = f.variable(len);
    // Where the bytes are, if they have to be looked at one by one.
    let from = f.add_p_imm(input, 4);
    let from = f.variable(from);
    f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);

    // Short strings stay in registers. The first 4 bytes are the length.
    let bytes = f.fmov_d_x(first);
    let bytes: Val<B16> = f.ins_high(bytes.cast(), rest).cast();
    let inside = f.constant::<B16>(std::array::from_fn(|i| if i < 4 { 0 } else { 0xff }));
    let bytes_inside = f.and::<B16>(bytes, inside);
    let any = any_others(f, bytes_inside);
    f.branch_not_zero(any, others);
    let bytes = f.fmov_d_x(first);
    let bytes: Val<B16> = f.ins_high(bytes.cast(), rest).cast();
    let changed = change_ascii(f, case, bytes);
    let changed = f.select::<B16>(inside, changed, bytes);
    let (new_first, new_rest) = (f.fmov_x_d(changed.cast()), f.umov_x_high(changed.cast::<D2>()));
    f.stp_x(new_first, new_rest, out, 0);
    f.jump(done);

    f.place(long);
    let start = address(f, rest);
    f.set(from, start);
    let (at, to, missing) = (f.variable(start), f.get(strings), f.get(len));
    let (to, missing) = (f.variable(to), f.variable(missing));
    let none = f.constant::<B16>([0; 16]);
    let all = f.variable(none);
    let step = |f: &mut Builder, bytes: Val<Q>| {
        let changed = change_ascii(f, case, bytes.cast());
        f.str_q(changed.cast::<Q>(), to, 0);
    };
    let last = f.label();
    let more = f.place_here();
    f.branch_x_imm(missing, Cond::BelowEq, 16, last);
    let bytes = f.ldr_q(at, 0);
    step(f, bytes);
    let seen = f.orr::<B16>(all, bytes.cast::<B16>());
    f.set(all, seen);
    for pointer in [at, to] {
        let after = f.add_p_imm(pointer, 16);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(missing, 16);
    f.set(missing, fewer);
    f.jump(more);
    f.place(last);
    let bytes = f.ldr_q(at, 0);
    step(f, bytes);
    let [inside] = first_bytes(f, missing);
    let bytes = f.and::<B16>(bytes.cast::<B16>(), inside.cast::<B16>());
    let seen = f.orr::<B16>(all, bytes);
    let any = any_others(f, seen);
    f.branch_not_zero(any, others);
    let start = f.ldr_w(strings, 0);
    let first = f.add_x_lsl(len, start, 32);
    let zero = f.constant::<P>(0);
    let rest = f.distance(strings, zero);
    f.stp_x(first, rest, out, 0);
    let after = f.add_p(strings, len);
    f.set(strings, after);
    f.jump(done);

    f.place(others);
    change_all(f, case, from, len, strings, out);

    f.place(done);
    for (pointer, by) in [(input, size_of::<Bytes>()), (out, size_of::<Bytes>())] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(end);
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    builder.finish()
}

/// Changes a string that has other characters as well, starting at `from`. Goes from one run of ASCII to the next one.
fn change_all(f: &mut Builder, case: Case, from: Var<P>, len: Var<X>, strings: Var<P>, out: Var<P>) {
    let Table { pages, entries } = case.table();
    let end = f.add_p(from, len);
    let (end, to) = (f.variable(end), f.get(strings));
    let to = f.variable(to);
    let (ascii, other, done) = (f.label(), f.label(), f.label());
    let zero = f.constant::<X>(0);

    f.place(ascii);
    let bytes = f.ldr_q(from, 0);
    let changed = change_ascii(f, case, bytes.cast());
    f.str_q(changed.cast::<Q>(), to, 0);
    let bits = f.constant::<B16>([0x80; 16]);
    let others = f.cmtst_16b(bytes.cast(), bits);
    let others = f.nibbles_16b(others);
    let others = f.fmov_x_d(others);
    let count = f.trailing_zeros_x(others);
    let count = f.lsr_x(count, 2);
    let left = f.distance(end, from);
    let count = f.select_x(count, Cond::Below, left, count, left);
    for pointer in [from, to] {
        let after = f.add_p(pointer, count);
        f.set(pointer, after);
    }
    let left = f.sub_x(left, count);
    f.branch_x(left, Cond::Eq, zero, done);
    let byte = f.ldrb(from, 0);
    f.branch_x_imm(byte, Cond::Below, 0x80, ascii);

    f.place(other);
    let Character { size, bytes, page, last } = Character::read(f, from);
    let most = f.constant::<X>(pages.len() as u64 - 1);
    let page = f.select_x(page, Cond::Above, most, most, page);
    let (pages, entries) = (f.constant::<P>(pages.as_ptr() as u64), f.constant::<P>(entries.as_ptr() as u64));
    let page = f.ldrh_at(pages, page);
    let entry = f.add_x_lsl(last, page, 6);
    let entry = f.ldr_w_at(entries, entry);
    let changed = f.eor_x(bytes, entry);
    f.str_w(changed, to, 0);
    let unused = f.leading_zeros_x(changed);
    let unused = f.lsr_x(unused, 3);
    let eight = f.constant::<X>(8);
    let new_size = f.sub_x(eight, unused);
    let after = f.add_p(to, new_size);
    f.set(to, after);
    let after = f.add_p(from, size);
    f.set(from, after);
    let zero_p = f.constant::<P>(0);
    let [at, limit] = [from, end].map(|pointer| f.distance(pointer, zero_p));
    f.branch_x(at, Cond::AboveEq, limit, done);
    let byte = f.ldrb(from, 0);
    f.branch_x_imm(byte, Cond::AboveEq, 0x80, other);
    f.jump(ascii);

    f.place(done);
    let len = f.distance(to, strings);
    let [first, rest] = text_at(f, len, strings.fixed());
    f.stp_x(first, rest, out, 0);
    let to = f.get(to);
    f.set(strings, to);
}

/// A character that isn't ASCII.
pub struct Character {
    /// How many bytes it has, and these as a number.
    pub size: Val<X>,
    pub bytes: Val<X>,
    /// Its number without the last 6 bits, and those.
    pub page: Val<X>,
    pub last: Val<X>,
}

impl Character {
    pub fn read(f: &mut Builder, from: Var<P>) -> Character {
        let zero = f.constant::<X>(0);
        // How many bytes the character has: as many as there are ones before the first zero. Bytes that can't start one stay as they are.
        let bytes = f.ldur_w(from, 0);
        let reversed = f.rev_x(bytes);
        let flipped = f.orn_x(zero, reversed);
        let size = f.leading_zeros_x(flipped);
        let four = f.constant::<X>(4);
        let size = f.select_x(size, Cond::Above, four, four, size);
        let bits = f.lsl_x(size, 3);
        let all = f.constant::<X>(64);
        let missing = f.sub_x(all, bits);
        // Only these bytes, in the order of the string and the other way around.
        let number = f.lsr_x_by(reversed, missing);
        let bytes = f.lsl_x_by(bytes, missing);
        let bytes = f.lsr_x_by(bytes, missing);
        // All bytes but the first one have 6 bits of the number. In a character with 3 bytes, the first one still has a bit that says that.
        let six = |f: &mut Builder, start: u32| f.ubfx_x(number, BitRange { start, len: 6 });
        let (last, middle, before) = (six(f, 0), six(f, 8), six(f, 16));
        let first = f.ubfx_x(number, BitRange { start: 24, len: 3 });
        let page = f.add_x_lsl(middle, before, 6);
        let page = f.add_x_lsl(page, first, 12);
        let mark = f.constant::<X>(0x20 << 6);
        let without = f.sub_x(page, mark);
        let three = f.constant::<X>(3);
        let page = f.select_x(size, Cond::Eq, three, without, page);
        Character { size, bytes, page, last }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If this fails after an update of Rust, there are new letters.
    #[test]
    fn all_cases_are_known() {
        let known: BTreeSet<char> = with_cases().collect();
        let has_another = |char: &char| lower(*char) != *char || upper(*char) != *char || char.to_uppercase().count() > 1 || char.to_lowercase().count() > 1;
        assert_eq!(('\0'..=char::MAX).filter(has_another).find(|char| !known.contains(char)), None);
    }

    /// Also for the characters that aren't looked at while making a table.
    #[test]
    fn tables_have_all_changes() {
        for case in [Case::Upper, Case::Lower, Case::WithoutAccents] {
            let Table { pages, entries } = case.table();
            for char in '\0'..=char::from_u32(LAST).unwrap() {
                let difference = entries[pages[char as usize >> 6] as usize * 64 + (char as usize & 63)];
                assert_eq!(difference == 0, case.changed(char) == Some(char), "{case:?} of {char:?}");
            }
        }
    }
}
