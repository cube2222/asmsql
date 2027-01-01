//! Functions of [intervals that are stored with their months and days](kernels::generate::intervals).

use super::{SHORT_TEXT, TextVars, WorkSize, NEW_TEXT_SLACK, length, prefix};
use crate::{calendar::DAY, generate::TextWriter, write_interval};
pub use kernels::generate::intervals::{LARGE, LONG, MONTH, is_cut, length_of, pack, pack_large, simple_pack, simple_pack_large, unpacked};
use backend::{Builder, Cond, P, Val, Var, X};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntervalPart {
    Months,
    Days,
    /// The time that's left. It's also right if the length has only kept its lowest 64 bits.
    Micros,
}

pub fn simple_part(part: IntervalPart, bytes: &[u8]) -> i64 {
    let [months, days, micros] = unpacked(bytes);
    match part {
        IntervalPart::Months => months,
        IntervalPart::Days => days,
        IntervalPart::Micros => micros,
    }
}

/// What large ones are compared by.
pub fn simple_length(bytes: &[u8]) -> Vec<u8> {
    bytes[..bytes.len().min(SHORT_TEXT)].to_vec()
}

/// The same as [`simple_length`]. Nulls can be empty.
pub fn length_of_large(f: &mut Builder, text: TextVars) -> [Val<X>; 2] {
    let at = text.start(f);
    let rest = f.ldur_x(at, 4);
    let high = f.lsr_x(text.first, 32);
    let short = f.constant::<X>(SHORT_TEXT as u64);
    [f.add_x_lsl(short, high, 32), rest]
}

/// The most bytes that one can have as text: `-178956970 years -11 months -2147483648 days -2562047788:00:54.775807`, and some more.
const LONGEST: usize = 80;

pub fn text_size(count: usize) -> WorkSize {
    WorkSize { strings: count * LONGEST + NEW_TEXT_SLACK, ..WorkSize::default() }
}

/// See [`write_interval`].
pub fn simple_text(bytes: &[u8]) -> Vec<u8> {
    let mut text = String::new();
    write_interval(&mut text, unpacked(bytes)).expect("strings can have any length");
    text.into_bytes()
}

/// The same as [`simple_text`]. This starts new blocks. New strings go to `strings`, which moves on.
pub fn print(f: &mut Builder, is_large: bool, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let parts = all_parts(f, is_large, text);
    let mut writer = TextWriter::new(f, strings);
    writer.interval_parts(parts);
    writer.finish(None)
}

/// Months, days, and the time that these leave of the length.
fn all_parts(f: &mut Builder, is_large: bool, text: TextVars) -> [Val<X>; 3] {
    let length = if is_large {
        let at = text.start(f);
        let low = f.ldur_x(at, 4);
        f.rev_x(low)
    } else {
        prefix(f, text.first, text.rest, 64)
    };
    let [months, days] = [IntervalPart::Months, IntervalPart::Days].map(|part| self::part(f, part, is_large, text));
    let (month, day) = (f.constant::<X>(MONTH as u64), f.constant::<X>(DAY as u64));
    let rest = f.msub_x(months, month, length);
    [months, days, f.msub_x(days, day, rest)]
}

/// The same as [`simple_part`].
pub fn part(f: &mut Builder, part: IntervalPart, is_large: bool, text: TextVars) -> Val<X> {
    if part == IntervalPart::Micros {
        let [_, _, micros] = all_parts(f, is_large, text);
        return micros;
    }
    if is_large {
        let at = text.start(f);
        return f.ldrsw(at, if part == IntervalPart::Days { 12 } else { 16 });
    }
    let (at, len) = (text.start(f), length(f, text.first));
    // The highest one of some bits is the sign.
    let signed = |f: &mut Builder, bits: Val<X>, above: usize, len: usize| {
        let top = f.lsl_x(bits, above);
        f.asr_x(top, 64 - len)
    };
    let both = f.ldr_w(at, 8);
    let (short, long) = match part {
        IntervalPart::Days => (signed(f, both, 48, 16), signed(f, both, 32, 32)),
        IntervalPart::Months => {
            let own = f.ldr_w(at, 12);
            (signed(f, both, 32, 16), signed(f, own, 32, 32))
        }
        IntervalPart::Micros => unreachable!("it's what the others leave"),
    };
    let most = f.constant::<X>(SHORT_TEXT as u64);
    f.select_x(len, Cond::BelowEq, most, short, long)
}
