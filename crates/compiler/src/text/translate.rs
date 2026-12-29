//! `translate`, which replaces characters by others, or leaves them out.
//!
//! What becomes of each character is in tables, so that ASCII doesn't need any branches: 4 bytes are written for each character, and the next ones start where those that
//! count end.
//!
//! ```text
//! translate('(030) 12', '() ', '-') → "-030" "12":
//! byte → table → "-", 1 → write 4 bytes, and go on after the first
//!                " ", 0 → write 4 bytes, and go on in the same place
//! ```

use super::{NEW_TEXT_SLACK, TextVars, WorkSize, length, new::NewString};
use backend::{BitRange, Builder, Cond, P, Val, Var, X};
use std::{collections::HashMap, fmt, ops::Range, sync::Arc};

const ASCII: usize = 0x80;

/// How many bytes it looks at together, as long as they are ASCII.
const EACH: usize = 8;

/// The most bytes of a character.
const LONGEST: usize = 4;

/// What becomes of some characters, in a form that generated code reads.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Translate {
    from: Arc<str>,
    to: Arc<str>,
    /// For each byte of ASCII: what's written, and how many bytes of it count in the high half.
    ascii: Arc<[u64]>,
    /// The other characters that change, each of them in the place that [`Others::place`] gives.
    others: Option<Others>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Others {
    /// Pairs of a character and what's written, which is the same as above. In places without one, both are 0.
    table: Arc<[u64]>,
    factor: u32,
}

impl Others {
    /// Finds a factor where no two characters have the same place.
    fn new(others: &[(u64, u64)]) -> Others {
        // A larger table has fewer collisions, so it always ends.
        for size in (0..).map(|more| (2 * others.len()).next_power_of_two() << more) {
            'factors: for factor in (0..1000u32).map(|number| (2 * number + 1).wrapping_mul(0x9e37_79b9)) {
                let mut table = vec![0; 2 * size];
                for (char, written) in others {
                    let place = 2 * Others::place(*char, factor, size);
                    if table[place] != 0 {
                        continue 'factors;
                    }
                    (table[place], table[place + 1]) = (*char, *written);
                }
                return Others { table: table.into(), factor };
            }
        }
        unreachable!("there's always a larger one")
    }

    /// The highest bits of a product.
    fn place(char: u64, factor: u32, size: usize) -> usize {
        (char as u32).wrapping_mul(factor) as usize >> (u32::BITS - size.ilog2())
    }
}

/// A character as a number, with its first byte in the lowest bits.
fn number(char: char) -> u64 {
    let mut bytes = [0; 8];
    char.encode_utf8(&mut bytes);
    u64::from_le_bytes(bytes)
}

/// What's written in place of a character.
fn written(char: Option<char>) -> u64 {
    char.map_or(0, |char| number(char) | (char.len_utf8() as u64) << 32)
}

/// What becomes of each character that changes. If one is there twice, the first one counts. If there's nothing in its place, it's left out.
fn changes(from: &str, to: &str) -> HashMap<char, Option<char>> {
    let mut to = to.chars();
    let mut changes = HashMap::new();
    from.chars().for_each(|char| {
        let new = to.next();
        changes.entry(char).or_insert(new);
    });
    changes
}

/// A simple version, for tests and constants.
pub fn simple(text: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let changes = changes(&String::from_utf8_lossy(from), &String::from_utf8_lossy(to));
    String::from_utf8_lossy(text).chars().filter_map(|char| changes.get(&char).copied().unwrap_or(Some(char))).collect::<String>().into_bytes()
}

/// How long a string with this many bytes can get.
pub fn longest(len: usize) -> usize {
    // The last character may seem to have more bytes than there are.
    LONGEST * (len + 1)
}

impl Translate {
    pub fn new(from: &[u8], to: &[u8]) -> Translate {
        let (from, to) = (String::from_utf8_lossy(from), String::from_utf8_lossy(to));
        let changes = changes(&from, &to);
        let ascii = (0..ASCII as u8).map(|byte| written(changes.get(&(byte as char)).copied().unwrap_or(Some(byte as char)))).collect();
        let mut others: Vec<(u64, u64)> = changes.iter().filter(|(char, _)| !char.is_ascii()).map(|(char, new)| (number(*char), written(*new))).collect();
        others.sort();
        Translate { ascii, others: (!others.is_empty()).then(|| Others::new(&others)), from: from.into(), to: to.into() }
    }

    pub fn apply(&self, text: &[u8]) -> Vec<u8> {
        simple(text, self.from.as_bytes(), self.to.as_bytes())
    }

    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        WorkSize { strings: lens.map(longest).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() }
    }

    /// The memory that its code reads.
    pub fn memory(&self) -> Vec<Range<usize>> {
        [Some(&self.ascii), self.others.as_ref().map(|others| &others.table)].into_iter().flatten().map(|table| {
            let range = table.as_ptr_range();
            range.start as usize..range.end as usize
        }).collect()
    }

    /// Emits it for a single string. This starts new blocks. New strings go to `strings`, which moves on.
    pub fn emit(&self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        let ascii = f.constant::<P>(self.ascii.as_ptr() as u64);
        each_character(f, text, strings, |f, [char, len]| {
            let Some(others) = &self.others else { return [char, len].map(|number| f.get(number)) };
            let (factor, table) = (f.constant::<X>(others.factor as u64), f.constant::<P>(others.table.as_ptr() as u64));
            let place = f.mul_x(char, factor);
            let place = f.lsl_x(place, 32);
            let size = others.table.len() / 2;
            let place = f.lsr_x(place, u64::BITS as usize - size.ilog2() as usize);
            let place = f.add_p_scaled(table, place, 4);
            let (other, new) = f.ldp_x(place, 0);
            let count = f.lsr_x(new, 32);
            [(new, char), (count, len)].map(|(new, same)| f.select_x(other, Cond::Eq, char, new, same))
        }, Some(ascii))
    }
}

/// Writes something for each character of a string, given its bytes and how many there are. `change` returns the same for what's written, and can start new blocks. For ASCII,
/// that's in a table, if there's one.
fn each_character(f: &mut Builder, text: TextVars, strings: Var<P>, change: impl FnOnce(&mut Builder, [Var<X>; 2]) -> [Val<X>; 2], ascii: Option<Val<P>>) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let end = f.add_p(start, len);
    let (at, end) = (f.variable(start), f.variable(end));
    let result = NewString::new(f, strings);
    let (next, single, others, done) = (f.label(), f.label(), f.label(), f.label());
    let from_table = |f: &mut Builder, ascii: Val<P>, byte: Val<X>, end: Val<P>| {
        let new = f.ldr_x_at(ascii, byte);
        f.str_w(new, end, 0);
        let count = f.lsr_x(new, 32);
        f.add_p(end, count)
    };
    f.place(next);
    if let Some(ascii) = ascii {
        let left = f.distance(end, at);
        f.branch_x_imm(left, Cond::Below, EACH, single);
        let bytes = f.ldr_x(at, 0);
        let bytes = f.variable(bytes);
        let marks = f.constant::<X>(u64::from_le_bytes([ASCII as u8; EACH]));
        let marks = f.and_x(bytes, marks);
        f.branch_not_zero(marks, single);
        let mut to = f.get(result.end);
        for i in 0..EACH {
            let byte = f.ubfx_x(bytes, BitRange { start: 8 * i as u32, len: 8 });
            to = from_table(f, ascii, byte, to);
        }
        f.set(result.end, to);
        let after = f.add_p_imm(at, EACH);
        f.set(at, after);
        f.jump(next);
    }
    f.place(single);
    f.branch_p(at, Cond::AboveEq, end, done);
    if let Some(ascii) = ascii {
        let byte = f.ldrb(at, 0);
        let byte = f.variable(byte);
        f.branch_x_imm(byte, Cond::AboveEq, ASCII, others);
        let to = f.get(result.end);
        let to = from_table(f, ascii, byte.fixed(), to);
        f.set(result.end, to);
        let after = f.add_p_imm(at, 1);
        f.set(at, after);
        f.jump(next);
    }
    f.place(others);
    let char = character(f, at);
    let after = f.add_p(at, char[1]);
    f.set(at, after);
    let [new, count] = change(f, char);
    f.str_w(new, result.end, 0);
    result.skip(f, count);
    f.jump(next);
    f.place(done);
    result.finish(f)
}

/// The character at an address, as in [`number`], and how many bytes it has. If it isn't valid, that's also between 1 and 4.
fn character(f: &mut Builder, at: Var<P>) -> [Var<X>; 2] {
    let bytes = f.ldur_w(at, 0);
    let all = f.constant::<X>(u64::MAX);
    // The first byte starts with as many ones as there are bytes, or with a zero if there's only one.
    let ones = f.eor_x(bytes, all);
    let ones = f.lsl_x(ones, 56);
    let count = f.leading_zeros_x(ones);
    let (one, most) = (f.constant::<X>(1), f.constant::<X>(LONGEST as u64));
    let count = f.select_x(count, Cond::Below, one, one, count);
    let count = f.select_x(count, Cond::Above, most, most, count);
    let bits = f.lsl_x(count, 3);
    let after = f.lsl_x_by(all, bits);
    let char = f.bic_x(bytes, after);
    [f.variable(char), f.variable(count)]
}

/// The same as [`Translate::emit`] if the characters aren't constant. It looks for each one in the list of those that change.
pub fn emit(f: &mut Builder, [text, from, to]: [TextVars; 3], strings: Var<P>) -> [Val<X>; 2] {
    let [from, to] = [from, to].map(|text| {
        let (start, len) = (text.start(f), length(f, text.first));
        let end = f.add_p(start, len);
        [f.variable(start), f.variable(end)]
    });
    each_character(f, text, strings, |f, [char, len]| {
        let [at, new] = [from, to].map(|[start, _]| {
            let start = f.get(start);
            f.variable(start)
        });
        let result = [char, len].map(|number| {
            let number = f.get(number);
            f.variable(number)
        });
        let (next, found, done) = (f.label(), f.label(), f.label());
        f.place(next);
        f.branch_p(at, Cond::AboveEq, from[1], done);
        let [other, size] = character(f, at);
        f.branch_x(other, Cond::Eq, char, found);
        let after = f.add_p(at, size);
        f.set(at, after);
        // At its end, this one stays where it is.
        let [_, size] = character(f, new);
        let (left, zero) = (f.distance(to[1], new), f.constant::<X>(0));
        let step = f.select_x(left, Cond::Gt, zero, size.fixed(), zero);
        let after = f.add_p(new, step);
        f.set(new, after);
        f.jump(next);

        f.place(found);
        let replacement = character(f, new);
        let (left, zero) = (f.distance(to[1], new), f.constant::<X>(0));
        let left = f.variable(left);
        for (result, new) in result.iter().zip(replacement) {
            let new = f.select_x(left, Cond::Gt, zero, new.fixed(), zero);
            f.set(*result, new);
        }
        f.place(done);
        result.map(|number| f.get(number))
    }, None)
}

impl fmt::Debug for Translate {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Translate({:?}, {:?})", self.from, self.to)
    }
}
