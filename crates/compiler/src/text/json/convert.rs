//! Numbers, dates, and true or false from values in JSON.
//!
//! The kernel converts them right where they are, with the same code as for [fields in files](crate::lines). It only does the usual ways to
//! write a value. All others go to the simple version here, and so does everything that can't be converted, because an error has to
//! say what's wrong.

use super::{find::Texts, parse::unescaped};
use crate::{
    Type, float_order,
    lines::{Source, dates::{date, timestamp}, ends, numbers, others_before, whole_number},
    parse_text,
};
use backend::{B16, BitRange, Builder, Cond, Function, Mask, P, Val, Var, X};
use std::ops::Range;

/// The value as another type, given its text without spaces around it. `None` if it can't be converted, which null can't be either.
///
/// Strings are converted like any other text. For numbers, half of the last digit goes to the even one if the result is a whole number,
/// as in files, and away from 0 if it's a decimal.
pub fn converted(value: &[u8], ty: Type) -> Option<i64> {
    let number = match (value[0], ty) {
        (b'"', _) => return parse_text(&unescaped(&value[1..value.len() - 1]), ty),
        (_, Type::Date | Type::Timestamp | Type::TimestampNs) => return None,
        (b't' | b'f', _) => return parse_text(if value[0] == b't' { b"1" } else { b"0" }, ty),
        (b'-' | b'0'..=b'9', Type::Boolean) => return Some((float_order(parse_text(value, Type::Float64)?, Type::Float64.stored()) != 0) as i64),
        (b'-' | b'0'..=b'9', Type::Int32 | Type::Int64) => whole_number(value, 0, true)?,
        (b'-' | b'0'..=b'9', _) => return parse_text(value, ty),
        _ => return None,
    };
    ty.limits().contains(number as i128).then_some(number)
}

/// The same, but only for values that are of this kind in JSON already.
pub fn same_kind(value: &[u8], ty: Type) -> Option<i64> {
    let is_kind = match ty {
        Type::Boolean => matches!(value[0], b't' | b'f'),
        Type::Int64 => value.iter().all(|byte| matches!(byte, b'-' | b'0'..=b'9')),
        _ => matches!(value[0], b'-' | b'0'..=b'9'),
    };
    if is_kind { converted(value, ty) } else { None }
}

/// What can come after a value, and what ends a string.
static ENDS: [u8; 256] = ends(b",}] \t\r\n", true);

pub fn memory() -> Vec<Range<usize>> {
    let range = ENDS.as_ptr_range();
    vec![range.start as usize..range.end as usize]
}

/// The value that each text has at the path, if there is one.
struct Values {
    texts: Texts,
    /// Whether it's a string, as 0 or 1.
    quoted: Var<X>,
}

impl Source for Values {
    fn f(&mut self) -> &mut Builder {
        &mut self.texts.f
    }

    fn others(&mut self, digits: Val<B16>, at: Val<P>, offset: usize) -> Val<X> {
        others_before(&mut self.texts.f, digits, self.texts.end, at, offset)
    }

    fn ends_at(&mut self, at: Val<P>) -> Val<X> {
        let Texts { f, end, .. } = &mut self.texts;
        let left = f.distance(*end, at);
        let is_end = f.compare_x_imm(left, Cond::Eq, 0);
        let (after, ends) = (f.ldrb(at, 0), f.constant::<P>(ENDS.as_ptr() as u64));
        let ends = f.ldrb_at(ends, after);
        // First the bit for plain values, and then the one for strings.
        let ends = f.lsr_x_by(ends, self.quoted);
        let ends = f.and_x_imm(ends, Mask(BitRange { start: 0, len: 1 }));
        f.orr_x(ends, is_end)
    }

    fn finish(&mut self, value: Val<X>, is_usual: Val<X>, _: Type) {
        let unusual = self.texts.unusual;
        self.texts.f.branch_zero(is_usual, unusual);
        let zero = self.texts.f.constant::<X>(0);
        self.texts.write([value, zero]);
    }
}

/// The rest of the kernel, once the path has been followed. `is_only` is for [`Form::Only`].
pub fn kernel(mut texts: Texts, ty: Type, is_only: bool) -> Function {
    let (at, missing) = (texts.at, texts.missing);
    let f = &mut texts.f;
    let zero = f.mov_x_imm(0);
    let quoted = f.variable(zero);
    let byte = f.ldrb(at, 0);
    if is_only && ty == Type::Boolean {
        f.branch_x_imm(byte, Cond::Below, b'f' as usize, missing);
        f.branch_x_imm(byte, Cond::Above, b't' as usize, missing);
        f.branch_x_imm(byte, Cond::Eq, b'n' as usize, missing);
    } else if is_only {
        // Everything else starts with a quote, a letter or a bracket.
        f.branch_x_imm(byte, Cond::Above, b'9' as usize, missing);
        f.branch_x_imm(byte, Cond::Eq, b'"' as usize, missing);
    } else {
        f.branch_x_imm(byte, Cond::Eq, b'n' as usize, missing);
        // Usually, all values are strings, or none of them.
        let go_on = f.label();
        f.branch_x_imm(byte, Cond::Ne, b'"' as usize, go_on);
        let (inside, one) = (f.add_p_imm(at, 1), f.mov_x_imm(1));
        f.set(at, inside);
        f.set(quoted, one);
        f.place(go_on);
    }
    let mut source = Values { texts, quoted };
    match ty {
        Type::Int32 | Type::Int64 => numbers::integer(&mut source, at.fixed(), ty),
        Type::Float32 | Type::Float64 => numbers::float(&mut source, at.fixed(), ty),
        Type::Decimal { digits, scale } => numbers::decimal(&mut source, at.fixed(), digits, scale),
        Type::Boolean => words(&mut source, at),
        Type::Date | Type::Timestamp | Type::TimestampNs => {
            // A date alone is usual for timestamps, and the other way around.
            let has_time = source.f().label();
            let after = source.f().ldrb(at, b"0000-00-00".len());
            source.f().branch_x_imm(after, Cond::Ne, b'"' as usize, has_time);
            date(&mut source, at.fixed(), ty);
            source.f().place(has_time);
            timestamp(&mut source, at.fixed(), ty);
        }
        Type::Text | Type::Json => unreachable!("these are strings"),
    }
    source.texts.into_function()
}

/// `true` and `false`. Numbers and all other strings are unusual.
fn words(source: &mut Values, at: Var<P>) {
    let f = source.f();
    let (word, last) = (f.ldur_w(at, 0), f.ldrb(at, 4));
    let [is_true, is_false] = [b"true", b"fals"].map(|text| {
        let text = f.constant::<X>(u32::from_le_bytes(*text) as u64);
        f.compare_x(word, Cond::Eq, text)
    });
    let has_last = f.compare_x_imm(last, Cond::Eq, b'e' as usize);
    let is_false = f.and_x(is_false, has_last);
    let end = f.add_p_imm(at, 4);
    let end = f.add_p(end, is_false);
    let is_word = f.orr_x(is_true, is_false);
    let ends = source.ends_at(end);
    let is_usual = source.f().and_x(ends, is_word);
    source.finish(is_true, is_usual, Type::Boolean);
}
