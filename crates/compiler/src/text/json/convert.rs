//! Numbers, dates, and true or false from values in JSON.
//!
//! The kernel converts them right where they are, with the same code as for [fields in files](crate::lines). It only does the usual ways to
//! write a value. All others go to the simple version here, and so does everything that can't be converted, because an error has to
//! say what's wrong.

use super::{find::Texts, parse::unescaped};
use crate::{Comparison, Type, float_order, parse_text};
use kernels::generate::lines::{Source, dates::{date, time, timestamp}, ends, numbers, others_before, whole_number};
use backend::{B16, BitRange, Builder, Cond, D2, Label, Mask, P, Val, Var, X};
use std::ops::Range;

/// The value as another type, given its text without spaces around it. `None` if it can't be converted, which null can't be either.
///
/// Strings are converted like any other text. For numbers, half of the last digit goes to the even one if the result is a whole number,
/// as in files, and away from 0 if it's a decimal.
pub fn converted(value: &[u8], ty: Type) -> Option<i64> {
    let number = match (value[0], ty) {
        (b'"', _) => return parse_text(&unescaped(&value[1..value.len() - 1]), ty),
        (_, Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) | Type::Time | Type::TimeNs) => return None,
        (b't' | b'f', _) => return parse_text(if value[0] == b't' { b"1" } else { b"0" }, ty),
        (b'-' | b'0'..=b'9', Type::Boolean) => return Some((float_order(parse_text(value, Type::Float64)?, Type::Float64.stored()) != 0) as i64),
        (b'-' | b'0'..=b'9', Type::Int32 | Type::Int64) => whole_number(value, 0, true)?,
        (b'-' | b'0'..=b'9', Type::UInt64) => return parse_text(value, ty).or_else(|| Some(u64::try_from(whole_number(value, 0, true)?).ok()? as i64 ^ i64::MIN)),
        (b'-' | b'0'..=b'9', _) => return parse_text(value, ty),
        _ => return None,
    };
    ty.limits().contains(number as i128).then_some(number)
}

/// The whole number that a value is, without rounding anything. `None` if it's something else, or has more than 64 bits. So a value either has
/// a whole number, or its float isn't the same as any number with 64 bits.
pub fn whole(value: &[u8]) -> Option<i64> {
    match value[0] {
        b't' | b'f' => Some((value[0] == b't') as i64),
        b'-' | b'0'..=b'9' => exactly_whole(value),
        b'"' => {
            let text = unescaped(&value[1..value.len() - 1]);
            let float = f64::from_bits(parse_text(&text, Type::Float64)? as u64);
            // Text can be written in more ways, but only large numbers need more than the float.
            if float.abs() < (1u64 << 53) as f64 { (float.fract() == 0.0).then_some(float as i64) } else { exactly_whole(text.trim_ascii()) }
        }
        _ => None,
    }
}

/// The same for a number in JSON: `5`, `5.0`, `0.5e1` and `50e-1` are the same. `None` if it isn't one, or has more
/// than 64 bits.
fn exactly_whole(number: &[u8]) -> Option<i64> {
    let text = std::str::from_utf8(number).ok()?;
    let (text, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let (sign, text) = text.strip_prefix('-').map_or((1, text), |text| (-1, text));
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = [whole, fraction].concat();
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    let last = digits.trim_end_matches('0');
    // How many zeros come after the last digit that isn't one, or how many digits of the fraction are left if it's negative. If the exponent
    // itself doesn't fit, it can't be a number with 64 bits either.
    let zeros = exponent.parse::<i32>().ok()? as i64 + (digits.len() - last.len()) as i64 - fraction.len() as i64;
    if zeros < 0 || zeros + last.len() as i64 > 19 {
        return None;
    }
    i64::try_from(sign * last.parse::<i128>().ok()? * 10i128.pow(zeros as u32)).ok()
}

/// What can come after a value, and what ends a string.
static ENDS: [u8; 256] = ends(b",}] \t\r\n", true);

pub fn memory() -> Vec<Range<usize>> {
    let range = ENDS.as_ptr_range();
    vec![range.start as usize..range.end as usize]
}

/// The current value of each text.
struct Values<'t> {
    texts: &'t mut Texts,
    /// Whether it's a string, as 0 or 1.
    quoted: Var<X>,
    /// If a float is only compared with another one, where to go on if that's true.
    compares: Option<(Comparison, f64, Label)>,
}

impl Source for Values<'_> {
    fn f(&mut self) -> &mut Builder {
        &mut self.texts.f
    }

    fn others(&mut self, digits: Val<B16>, at: Val<P>, offset: usize) -> Val<X> {
        others_before(&mut self.texts.f, digits, self.texts.end, at, offset)
    }

    fn ends_at(&mut self, at: Val<P>) -> Val<X> {
        let Texts { f, end, .. } = &mut *self.texts;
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
        if let Some((op, constant, yes)) = self.compares {
            let f = &mut self.texts.f;
            let (value, constant) = (f.fmov_d_x(value).cast(), f.constant::<D2>([constant.to_bits(); 2]));
            let hits = match op {
                Comparison::Eq | Comparison::Ne => f.fcmeq_2d(value, constant),
                Comparison::Gt => f.fcmgt_2d(value, constant),
                Comparison::Ge => f.fcmge_2d(value, constant),
                Comparison::Lt => f.fcmgt_2d(constant, value),
                Comparison::Le => f.fcmge_2d(constant, value),
            };
            let hit = f.fmov_x_d(hits.cast());
            if op == Comparison::Ne { f.branch_zero(hit, yes) } else { f.branch_not_zero(hit, yes) }
            return self.texts.f.jump(self.texts.missing);
        }
        let zero = self.texts.f.constant::<X>(0);
        self.texts.write([value, zero]);
    }
}

/// Converts the value that starts here, and writes it. Everything that has to be rounded goes to the simple version.
pub fn convert(texts: &mut Texts, ty: Type) {
    let (at, missing) = (texts.at, texts.missing);
    let f = &mut texts.f;
    let zero = f.mov_x_imm(0);
    let quoted = f.variable(zero);
    let byte = f.ldrb(at, 0);
    f.branch_x_imm(byte, Cond::Eq, b'n' as usize, missing);
    // Usually, all values are strings, or none of them.
    let go_on = f.label();
    f.branch_x_imm(byte, Cond::Ne, b'"' as usize, go_on);
    let (inside, one) = (f.add_p_imm(at, 1), f.mov_x_imm(1));
    f.set(at, inside);
    f.set(quoted, one);
    f.place(go_on);
    let mut source = Values { texts, quoted, compares: None };
    match ty {
        Type::Int32 | Type::Int64 | Type::UInt64 => numbers::integer(&mut source, at.fixed(), ty),
        Type::Float32 | Type::Float64 => numbers::float(&mut source, at.fixed(), ty),
        Type::Decimal { digits, scale } => numbers::decimal(&mut source, at.fixed(), digits, scale),
        Type::Boolean => words(&mut source, at),
        Type::Time | Type::TimeNs => time(&mut source, at.fixed(), ty),
        Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) => {
            // A date alone is usual for timestamps, and the other way around.
            let has_time = source.f().label();
            let after = source.f().ldrb(at, b"0000-00-00".len());
            source.f().branch_x_imm(after, Cond::Ne, b'"' as usize, has_time);
            date(&mut source, at.fixed(), ty);
            source.f().place(has_time);
            timestamp(&mut source, at.fixed(), ty, true);
        }
        Type::Text | Type::Blob | Type::Uuid | Type::Json | Type::Interval(_) | Type::List(_) | Type::LargeDecimal { .. } | Type::Struct(_) | Type::Map(_) | Type::Small(_) | Type::Array(_) => unreachable!("these are strings, or never read"),
    }
}

/// Compares the number that starts here with another one. Goes on at `yes` if that's true, and otherwise as if nothing was found.
pub fn compare(texts: &mut Texts, op: Comparison, constant: f64, yes: Label) {
    let (at, zero) = (texts.at, texts.f.mov_x_imm(0));
    let quoted = texts.f.variable(zero);
    numbers::float(&mut Values { texts, quoted, compares: Some((op, constant, yes)) }, at.fixed(), Type::Float64);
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
