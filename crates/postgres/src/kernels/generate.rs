//! The function that goes through rows.

use super::{DAYS, Field, Kind, MICROSECONDS, Shape, UUID_ROOM, UUID_TEXT};
use crate::rows::SLACK;
use backend::{B16, BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use extension::{BATCH, SHORT_TEXT, calendar};

/// Goes through rows until one is broken, or until there are enough of them. Takes:
///
/// - where the first row starts, and where the last one ends. [`SLACK`] bytes after that can be read as well.
/// - how many rows there are, at least one
/// - for each column, where its values and the bits for its nulls go. All of these bits have to be set
/// - where to note values that are left to somebody else, see [`super::Unusual`]. There has to be room for all of them
/// - where to write two results: the start of the row after the last one, and the end of these notes
///
/// Returns how many rows it has read. If that's fewer than there are, the next one is broken.
///
/// **Nothing in the rows is trusted.** The place in a row is always at most [`SLACK`] bytes after a place that was compared with the end of the row, and never before its start.
pub fn generate(shape: Shape) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (row, last, count) = (f.parameter::<P>(), f.parameter::<P>(), f.parameter::<X>());
    let (columns, notes, results) = (f.parameter::<P>(), f.parameter::<P>(), f.parameter::<P>());
    let start = f.get(row);
    let mut reader = Reader { start: f.variable(start), at: f.uninitialized(), from: f.uninitialized(), end: f.uninitialized(), columns, notes, offset: 0, ahead: 0, broken: f.label(), later: vec![] };
    let to: Vec<Var<P>> = (0..shape.fields.len()).map(|number| f.ldr_p(columns, 16 * number)).collect::<Vec<_>>().into_iter().map(|to| f.variable(to)).collect();
    let zero = f.mov_x_imm(0);
    f.set(reader.at, zero);

    let next = f.place_here();
    // One byte for the kind of the message, four with the length of the rest, and two with the number of values.
    let (size, values) = (f.ldur_w(row, 1), f.ldurh(row, 5));
    let expected = f.constant::<X>((shape.fields.len() as u16).swap_bytes() as u64);
    f.branch_x(values, Cond::Ne, expected, reader.broken);
    let size = swapped_word(f, size);
    let end = f.add_p_imm(row, 1);
    let end = f.add_p(end, size);
    f.branch_p(end, Cond::Above, last, reader.broken);
    f.set(reader.end, end);
    let from = f.add_p_imm(row, 7);
    f.set(reader.from, from);
    (reader.offset, reader.ahead) = (0, 7);
    for (number, (field, to)) in shape.fields.iter().zip(to).enumerate() {
        reader.read(f, number, *field, to);
    }
    let from = f.add_p_imm(reader.from, reader.offset);
    f.branch_p(from, Cond::Ne, reader.end, reader.broken);
    let end = f.get(reader.end);
    f.set(row, end);
    let at = f.add_x_imm(reader.at, 1);
    f.set(reader.at, at);
    f.branch_x(reader.at, Cond::Below, count, next);

    f.place(reader.broken);
    f.str_p(row, results, 0);
    f.str_p(notes, results, 8);
    let at = f.get(reader.at);
    f.ret(at);
    f.set_rare(true);
    for later in std::mem::take(&mut reader.later) {
        reader.finish(f, later);
    }
    builder.finish()
}

struct Reader {
    /// The first row.
    start: Var<P>,
    /// The number of the current one.
    at: Var<X>,
    /// Somewhere in the row, and where it ends.
    from: Var<P>,
    end: Var<P>,
    columns: Var<P>,
    notes: Var<P>,
    /// How far after `from` the next value starts. As long as columns can't be null and always have the same size, nothing has to be calculated for it.
    offset: usize,
    /// The next value starts at most this many bytes after a place that's known to be in the row.
    ahead: usize,
    broken: Label,
    later: Vec<Later>,
}

/// Something that's rarely needed, and comes after everything else.
struct Later {
    number: usize,
    offset: usize,
    from: Label,
    back: Label,
    what: Rare,
}

enum Rare {
    /// If it's null, everything is fine. Otherwise, the row is broken.
    Null { width: usize },
    /// The value is left to somebody else.
    Unusual(Skipped),
}

/// How to get to the next value.
#[derive(Clone, Copy)]
enum Skipped {
    /// Everybody knows where it is.
    Nothing,
    /// After so many bytes of this one.
    Bytes(usize),
    /// After as many as its size says.
    Size,
}

/// The four bytes in the opposite order, as a number without a sign.
fn swapped_word(f: &mut Builder, word: Val<X>) -> Val<X> {
    let swapped = f.rev_x(word);
    f.lsr_x(swapped, 32)
}

impl Reader {
    /// Makes sure that so many bytes can be read from the next value on.
    fn need(&mut self, f: &mut Builder, bytes: usize) {
        if self.ahead + bytes <= SLACK {
            return;
        }
        let from = f.add_p_imm(self.from, self.offset);
        f.set(self.from, from);
        f.branch_p(from, Cond::Above, self.end, self.broken);
        (self.offset, self.ahead) = (0, 0);
    }

    fn later(&mut self, f: &mut Builder, number: usize, back: Label, what: Rare) -> Label {
        let from = f.label();
        self.later.push(Later { number, offset: self.offset, from, back, what });
        from
    }

    fn read(&mut self, f: &mut Builder, number: usize, Field { kind, nullable }: Field, to: Var<P>) {
        let back = f.label();
        match kind.sent() {
            Some(sent) => {
                // The size and the value, or a bit more if these are only a few bytes.
                self.need(f, (4 + sent).max(8));
                let otherwise = if nullable { self.later(f, number, back, Rare::Null { width: kind.width() }) } else { self.broken };
                let skipped = if nullable { Skipped::Bytes(sent) } else { Skipped::Nothing };
                self.fixed(f, number, kind, sent, otherwise, back, skipped, to);
                self.ahead += 4 + sent;
                if nullable {
                    let from = f.add_p_imm(self.from, self.offset + 4 + sent);
                    f.set(self.from, from);
                    self.offset = 0;
                } else {
                    self.offset += 4 + sent;
                }
                f.place(back);
            }
            None => {
                self.need(f, if kind == Kind::Bytes { 16 } else { 20 });
                let otherwise = if nullable { self.later(f, number, back, Rare::Null { width: kind.width() }) } else { self.broken };
                // A null has a size that's larger than any row.
                let size = f.ldur_w(self.from, self.offset);
                let size = swapped_word(f, size);
                let value = f.add_p_imm(self.from, self.offset + 4);
                let left = f.distance(self.end, value);
                f.branch_x(size, Cond::Gt, left, otherwise);
                match kind {
                    Kind::Decimal { digits, scale, is_large } => self.decimal(f, number, size, [digits, scale], is_large, back, to),
                    _ => self.bytes(f, size, value, to),
                }
                let after = f.add_p(value, size);
                f.set(self.from, after);
                (self.offset, self.ahead) = (0, 0);
                f.place(back);
            }
        }
    }

    /// A value that always has the same size.
    #[allow(clippy::too_many_arguments)]
    fn fixed(&mut self, f: &mut Builder, number: usize, kind: Kind, sent: usize, otherwise: Label, back: Label, skipped: Skipped, to: Var<P>) {
        if sent <= 4 {
            // Both come with a single instruction: the size in the upper half, and the value in the lower one.
            let both = f.ldur_x(self.from, self.offset);
            let both = f.rev_x(both);
            let size = f.lsr_x(both, 32);
            f.branch_x_imm(size, Cond::Ne, sent, otherwise);
            let value = match kind {
                Kind::Number { bytes: 2 } => {
                    let top = f.lsl_x(both, 32);
                    f.asr_x(top, 48)
                }
                Kind::Boolean => {
                    let byte = f.ubfx_x(both, BitRange { start: 24, len: 8 });
                    f.compare_x_imm(byte, Cond::Ne, 0)
                }
                Kind::Date => {
                    let top = f.lsl_x(both, 32);
                    let days = f.asr_x(top, 32);
                    // The largest and the smallest one are infinite. All dates of PostgreSQL are far below the largest one.
                    let unusual = self.later(f, number, back, Rare::Unusual(skipped));
                    let (before, most) = (f.constant::<X>(i32::MAX as u64), f.constant::<X>((i32::MAX as i64 - DAYS - 1 + i32::MAX as i64) as u64));
                    let place = f.add_x(days, before);
                    f.branch_x(place, Cond::Above, most, unusual);
                    let more = f.constant::<X>(DAYS as u64);
                    f.add_x(days, more)
                }
                _ => both,
            };
            f.str_w_at(value, to, self.at);
            return;
        }
        let size = f.ldur_w(self.from, self.offset);
        let expected = f.constant::<X>((sent as u32).swap_bytes() as u64);
        f.branch_x(size, Cond::Ne, expected, otherwise);
        if kind == Kind::Uuid {
            return self.uuid(f, to);
        }
        let value = f.ldur_x(self.from, self.offset + 4);
        let value = f.rev_x(value);
        let value = match kind {
            Kind::Timestamp => {
                let unusual = self.later(f, number, back, Rare::Unusual(skipped));
                let (smallest, more) = (f.constant::<X>(i64::MIN as u64), f.constant::<X>(MICROSECONDS as u64));
                f.branch_x(value, Cond::Eq, smallest, unusual);
                // This also finds the one that's infinite.
                f.add_x_checked(value, more, unusual)
            }
            Kind::Time => {
                let unusual = self.later(f, number, back, Rare::Unusual(skipped));
                let day = f.constant::<X>(calendar::DAY as u64);
                f.branch_x(value, Cond::Above, day, unusual);
                value
            }
            _ => value,
        };
        f.str_x_at(value, to, self.at);
    }

    /// Each half of a byte becomes a character, and there are four hyphens in between.
    fn uuid(&mut self, f: &mut Builder, to: Var<P>) {
        const NONE: u8 = 255;
        let hyphens = |places: &[usize]| {
            let mut bytes = [0; 16];
            places.iter().for_each(|place| bytes[*place] = b'-');
            bytes
        };
        let bytes = f.ldur_q(self.from, self.offset + 4).cast::<B16>();
        let (digits, low) = (f.constant::<B16>(*b"0123456789abcdef"), f.constant::<B16>([15; 16]));
        let (high, low) = (f.ushr_16b(bytes, 4), f.and::<B16>(bytes, low));
        let [first, second] = [f.zip1_16b(high, low), f.zip2_16b(high, low)].map(|places| f.tbl_16b(digits, places));
        // All 32 characters, moved to where they belong: 8, 4, 4, 4 and 12.
        let places = f.constant::<B16>([0, 1, 2, 3, 4, 5, 6, 7, NONE, 8, 9, 10, 11, NONE, 12, 13]);
        let start = f.tbl_16b(first, places);
        let between = f.constant::<B16>(hyphens(&[8, 13]));
        let start = f.orr::<B16>(start, between);
        let middle = f.ext_16b(first, second, 14);
        let places = f.constant::<B16>([0, 1, NONE, 2, 3, 4, 5, NONE, 6, 7, 8, 9, 10, 11, 12, 13]);
        let middle = f.tbl_16b(middle, places);
        let between = f.constant::<B16>(hyphens(&[2, 7]));
        let middle = f.orr::<B16>(middle, between);
        let last = f.umov_x_high(second.cast());
        let last = f.lsr_x(last, 32);

        let (texts, room) = (f.constant::<X>((16 * BATCH) as u64), f.constant::<X>(UUID_ROOM as u64));
        let texts = f.add_p(to, texts);
        let text = f.madd_p(texts, self.at.fixed(), room);
        f.stp_q(start, middle, text, 0);
        f.str_w(last, text, 32);
        // The size and the first four characters.
        let first = f.fmov_x_d(start.cast());
        let first = f.lsl_x(first, 32);
        let size = f.constant::<X>(UUID_TEXT as u64);
        let first = f.orr_x(first, size);
        let nothing = f.constant::<P>(0);
        let address = f.distance(text, nothing);
        let place = f.add_p_scaled(to, self.at.fixed(), 4);
        f.stp_x(first, address, place, 0);
    }

    /// As a [`Bytes`](extension::Bytes).
    fn bytes(&mut self, f: &mut Builder, size: Val<X>, value: Val<P>, to: Var<P>) {
        // The size and the first four bytes, and the eight after them.
        let (start, rest) = (f.ldur_x(self.from, self.offset), f.ldur_x(self.from, self.offset + 8));
        let start = f.and_x_imm(start, Mask(BitRange { start: 32, len: 32 }));
        let first = f.orr_x(start, size);
        let (kept, longest) = (f.constant::<P>(KEPT.as_ptr() as u64), f.constant::<X>(SHORT_TEXT as u64));
        let row = f.select_x(size, Cond::Above, longest, longest, size);
        let kept = f.add_p_scaled(kept, row, 4);
        let (first_bits, rest_bits) = f.ldp_x(kept, 0);
        let (first, rest) = (f.and_x(first, first_bits), f.and_x(rest, rest_bits));
        let nothing = f.constant::<P>(0);
        let address = f.distance(value, nothing);
        let rest = f.select_x(size, Cond::Above, longest, address, rest);
        let to = f.add_p_scaled(to, self.at.fixed(), 4);
        f.stp_x(first, rest, to, 0);
    }

    /// Up to four groups of digits are calculated here. That's enough for everything below a trillion with two digits after the point.
    #[allow(clippy::too_many_arguments)]
    fn decimal(&mut self, f: &mut Builder, number: usize, size: Val<X>, [digits, scale]: [u8; 2], is_large: bool, back: Label, to: Var<P>) {
        let unusual = self.later(f, number, back, Rare::Unusual(Skipped::Size));
        let (from, offset) = (self.from, self.offset);
        let head = f.ldur_x(from, offset + 4);
        let head = f.rev_x(head);
        let groups = f.lsr_x(head, 48);
        // The four numbers before the groups, and then these.
        let expected = f.lsl_x(groups, 1);
        let expected = f.add_x_imm(expected, 8);
        f.branch_x(size, Cond::Ne, expected, unusual);
        f.branch_x_imm(groups, Cond::Above, 4, unusual);
        // `NaN` and the like have other bits there.
        f.branch_any_x(head, Mask(BitRange { start: 31, len: 1 }), unusual);
        let is_negative = f.and_x_imm(head, Mask(BitRange { start: 30, len: 1 }));

        // The last group goes to the lowest 16 bits. Without any, the number is 0.
        let all = f.ldur_x(from, offset + 12);
        let all = f.rev_x(all);
        let (four, zero) = (f.constant::<X>(4), f.constant::<X>(0));
        let missing = f.sub_x(four, groups);
        let missing = f.lsl_x(missing, 4);
        let all = f.lsr_x_by(all, missing);
        let all = f.select_x(groups, Cond::Eq, zero, zero, all);
        // Two groups become one number each: `65536a + b` is `10000a + b` with `55536a` too much. Then the same with the two halves.
        let (upper, more) = (f.constant::<X>(0x0000_ffff_0000_ffff), f.constant::<X>(65_536 - 10_000));
        let high = f.and_x_lsr(upper, all, 16);
        let pairs = f.msub_x(high, more, all);
        let (high, more) = (f.lsr_x(pairs, 32), f.constant::<X>((1 << 32) - 100_000_000));
        let whole = f.msub_x(high, more, pairs);

        // The last group is at this place, and that says how many zeros are missing, or how many are too much.
        let top = f.lsl_x(head, 16);
        let place = f.asr_x(top, 48);
        let place = f.sub_x(place, groups);
        let places = f.constant::<X>((places_before(scale)) as u64);
        let place = f.add_x(place, places);
        f.branch_x_imm(place, Cond::AboveEq, PLACES, unusual);
        let table = f.constant::<P>(SCALES[scale as usize % 4].as_ptr() as u64);
        // Each entry has 32 bytes.
        let place = f.lsl_x(place, 1);
        let entry = f.add_p_scaled(table, place, 4);
        let (shift, by) = f.ldp_x(entry, 0);
        let shifted = f.lsr_x_by(whole, shift);
        let value = f.mul_x(shifted, by);
        // With up to 18 digits, the type says that the number fits, and that it has no more digits after the point. For all others, that has to be checked.
        if digits > 18 {
            let back = f.lsl_x_by(shifted, shift);
            f.branch_x(back, Cond::Ne, whole, unusual);
            let (most_before, most_after) = f.ldp_x(entry, 16);
            f.branch_x(whole, Cond::Above, most_before, unusual);
            f.branch_x(value, Cond::Above, most_after, unusual);
        } else {
            let limit = f.constant::<X>(10u64.pow(digits as u32));
            f.branch_x(value, Cond::AboveEq, limit, unusual);
        }
        let value = f.negate_if_x(value, is_negative);
        if is_large {
            // A text with 12 bytes: the size, and then the number with 96 bits, with the most significant byte first and the sign flipped.
            let high = f.asr_x(value, 63);
            let sign = f.constant::<X>(1 << 31);
            let high = f.eor_x(high, sign);
            let high = f.rev_x(high);
            let high = f.and_x_imm(high, Mask(BitRange { start: 32, len: 32 }));
            let size = f.constant::<X>(12);
            let (first, rest) = (f.orr_x(high, size), f.rev_x(value));
            let place = f.add_p_scaled(to, self.at.fixed(), 4);
            f.stp_x(first, rest, place, 0);
        } else if digits <= 9 {
            f.str_w_at(value, to, self.at);
        } else {
            f.str_x_at(value, to, self.at);
        }
    }

    /// Emits what comes after everything else.
    fn finish(&mut self, f: &mut Builder, Later { number, offset, from, back, what }: Later) {
        f.place(from);
        let size = f.ldur_w(self.from, offset);
        match what {
            Rare::Null { width } => {
                let null = f.constant::<X>(u32::MAX as u64);
                f.branch_x(size, Cond::Ne, null, self.broken);
                let (values, valid) = (f.ldr_p(self.columns, 16 * number), f.ldr_p(self.columns, 16 * number + 8));
                // Nobody uses the value, but nothing that's unknown should be there.
                let zero = f.constant::<X>(0);
                match width {
                    4 => f.str_w_at(zero, values, self.at),
                    8 => f.str_x_at(zero, values, self.at),
                    _ => {
                        let place = f.add_p_scaled(values, self.at.fixed(), 4);
                        f.stp_x(zero, zero, place, 0);
                    }
                }
                let byte = f.lsr_x(self.at, 3);
                let bit = f.and_x_imm(self.at, Mask(BitRange { start: 0, len: 3 }));
                let one = f.constant::<X>(1);
                let bit = f.lsl_x_by(one, bit);
                let place = f.add_p(valid, byte);
                let bits = f.ldrb(place, 0);
                let bits = f.bic_x(bits, bit);
                f.strb(bits, place, 0);
                let after = f.add_p_imm(self.from, offset + 4);
                f.set(self.from, after);
            }
            Rare::Unusual(skipped) => {
                let value = f.add_p_imm(self.from, offset + 4);
                let place = f.distance(value, self.start);
                let at = f.lsl_x(self.at, 32);
                let note = f.orr_x(place, at);
                let column = f.constant::<X>((number as u64) << 48);
                let note = f.orr_x(note, column);
                f.str_x(note, self.notes, 0);
                let notes = f.add_p_imm(self.notes, 8);
                f.set(self.notes, notes);
                let after = match skipped {
                    Skipped::Nothing => None,
                    Skipped::Bytes(bytes) => Some(f.add_p_imm(value, bytes)),
                    Skipped::Size => {
                        let size = swapped_word(f, size);
                        Some(f.add_p(value, size))
                    }
                };
                after.into_iter().for_each(|after| f.set(self.from, after));
            }
        }
        f.jump(back);
    }
}

/// The bits of a short text with each length that belong to it, and all of them for longer ones. The size is a part of it.
static KEPT: [[u64; 2]; SHORT_TEXT + 1] = {
    let mut bits = [[u64::MAX; 2]; SHORT_TEXT + 1];
    let mut len = 0;
    while len < SHORT_TEXT {
        let all = (1u128 << (32 + 8 * len)) - 1;
        bits[len] = [all as u64, (all >> 64) as u64];
        len += 1;
    }
    bits
};

/// How far the last group of a decimal can be from the last digit that's needed. The first entry is for the group that has this digit, or all of it if the scale is a multiple of 4.
const PLACES: usize = 7;

/// What a number whose last group is at a place has to be shifted by, and then multiplied with, given the scale modulo 4. In the first entry, there are up to three digits too much, which are always 0, so
/// that the division has no rest: by a power of 2 with the shift, and by a power of 5 with the multiplication, because each odd number has another one that gives 1 with 64 bits. All others only
/// need more zeros.
///
/// Then come the largest numbers that are fine before and after that. If zeros are added, the result has to fit in 63 bits. And if a division has a rest, the multiplication returns something above 10^17.
static SCALES: [[[u64; 4]; PLACES]; 4] = {
    let mut scales = [[[0; 4]; PLACES]; 4];
    let mut scale = 0;
    while scale < 4 {
        let too_many = (4 - scale) % 4;
        let mut place = 0;
        while place < PLACES {
            scales[scale][place] = if place == 0 {
                [too_many as u64, inverse(5u64.pow(too_many as u32)), u64::MAX, 10u64.pow(16)]
            } else {
                // With 20 digits and more, only 0 is possible.
                let zeros = (4 * place - too_many) as u32;
                [0, 10u64.wrapping_pow(zeros), (i64::MAX as u128 / 10u128.pow(zeros)) as u64, u64::MAX]
            };
            place += 1;
        }
        scale += 1;
    }
    scales
};

/// What an odd number has to be multiplied with to get 1, with 64 bits.
const fn inverse(odd: u64) -> u64 {
    // Each step makes twice as many bits right.
    let (mut result, mut step) = (odd, 0);
    while step < 6 {
        result = result.wrapping_mul(2u64.wrapping_sub(odd.wrapping_mul(result)));
        step += 1;
    }
    result
}

/// What has to be added to the place of the first group minus the number of groups to get to an entry of [`SCALES`].
const fn places_before(scale: u8) -> usize {
    1 + (scale as usize).div_ceil(4)
}
