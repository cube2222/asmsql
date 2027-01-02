//! Puts text together, and writes numbers, dates and so on as text. They look the same as in [`print`](crate::print).
//!
//! Every part becomes one or more pieces: a vector with up to 16 bytes, and how many of these count. All of the vector is stored
//! right after the piece before, so there are no branches that depend on how long a piece is.
//!
//! ```text
//! 1234.5 → digits of 1234 without zeros in front: "1234", 4 → "." with the digits of the rest: ".5", 2
//! ```

use super::{calendar::SingleDate, division::{divide, rounded_down}};
use crate::{Arithmetic, Bounds, ConstantText, DateFunction, IntervalKind, SHORT_TEXT, Type, calendar::DAY, plan::infinities, text::{address, length, numbers_at}};
use backend::{B16, BitRange, Builder, Cond, D2, H8, Label, Mask, P, S4, Val, Var, X};
use kernels::generate::{copy::copy, decode_text::AFTER};
use std::{array::from_fn, ops::Range};

/// How much is written after the end of a text.
pub const CONCAT_SLACK: usize = 64;

/// From some position on, moves these lanes to the front, and fills the rest with zeros.
static MOVE: [u8; 32] = {
    let mut table = [0xff; 32];
    let mut i = 0;
    while i < 16 {
        table[i] = i as u8;
        i += 1;
    }
    table
};

const POWERS: [u64; 20] = {
    let mut powers = [1; 20];
    let mut i = 1;
    while i < powers.len() {
        powers[i] = powers[i - 1] * 10;
        i += 1;
    }
    powers
};
static POWERS_OF_TEN: [u64; 20] = POWERS;

/// The memory that this reads apart from its input.
pub fn memory() -> Vec<Range<usize>> {
    fn range<T>(table: &[T]) -> Range<usize> {
        let range = table.as_ptr_range();
        range.start as usize..range.end as usize
    }
    vec![range(&AFTER), range(&MOVE), range(&POWERS_OF_TEN), range(&LARGE_POWERS[..]), crate::text::constants()]
}

/// The bits of [`Builder::nibbles_16b`] for one of 16 lanes.
const fn lane(number: u32) -> u64 {
    0xf << (4 * number)
}

/// A part of a [form](TextWriter::form_of): a fixed text, or a number that has at most this many digits.
pub enum FormPart<'a> {
    Text(&'a [u8]),
    Number(Var<X>, usize),
}

/// A date or a timestamp that can be infinite, and where to go on if it is.
#[derive(Clone, Copy)]
struct Infinite {
    number: Var<X>,
    infinity: i64,
    done: Label,
}

/// Writes a text for each row, one after the other.
pub struct TextWriter<'a> {
    pub f: &'a mut Builder,
    /// Where the text of the current row starts, and how many bytes it has so far.
    start: Var<P>,
    len: Var<X>,
    /// The first bytes of it. They stay in a register, because loading what was just written in several pieces takes long.
    head: Var<B16>,
    is_empty: bool,
    /// If it's set, pieces only count where it isn't 0.
    present: Option<Var<X>>,
}

impl<'a> TextWriter<'a> {
    pub fn new(f: &'a mut Builder, start: Var<P>) -> Self {
        let (zero, none) = (f.mov_x_imm(0), f.constant::<B16>([0; 16]));
        let (len, head) = (f.variable(zero), f.variable(none));
        TextWriter { f, start, len, head, is_empty: true, present: None }
    }

    /// Adds up to 16 bytes. The others can be anything.
    pub fn write(&mut self, bytes: Val<B16>, mut count: Val<X>) {
        let f = &mut *self.f;
        if let Some(present) = self.present {
            let zero = f.constant::<X>(0);
            count = f.select_x(present, Cond::Ne, zero, count, zero);
        }
        if std::mem::take(&mut self.is_empty) {
            f.str_q(bytes.cast::<backend::Q>(), self.start, 0);
            f.set(self.head, bytes);
            return f.set(self.len, count);
        }
        let at = f.add_p(self.start, self.len);
        f.str_q(bytes.cast::<backend::Q>(), at, 0);
        let (table, most) = (f.constant::<P>(AFTER.as_ptr() as u64), f.constant::<X>(16));
        let row = f.select_x(self.len, Cond::Above, most, most, self.len);
        let places = f.ldr_q_at(table, row);
        let head = f.tbx_16b(self.head, bytes, places.cast());
        f.set(self.head, head);
        let len = f.add_x(self.len, count);
        f.set(self.len, len);
    }

    /// The two numbers of the text. Both are 0 where `present` is, if it's set. Then goes on with the next text.
    pub fn finish(self, present: Option<Var<X>>) -> [Val<X>; 2] {
        let TextWriter { f, start, len, head, .. } = self;
        let mut len = len.fixed();
        let rest = f.ext_16b(head, head, 4);
        let (first, rest) = (f.fmov_x_d(head.fixed().cast()), f.fmov_x_d(rest.cast()));
        let first = f.add_x_lsl(len, first, 32);
        let mut numbers = numbers_at(f, len, first, rest, start.fixed());
        let zero = f.constant::<X>(0);
        if let Some(present) = present {
            let mut or_zero = |number: Val<X>| f.select_x(present, Cond::Ne, zero, number, zero);
            numbers = numbers.map(&mut or_zero);
            len = or_zero(len);
        }
        // Short ones don't need the memory.
        let longest = f.constant::<X>(SHORT_TEXT as u64);
        let taken = f.select_x(len, Cond::Above, longest, len, zero);
        let next = f.add_p(start, taken);
        f.set(start, next);
        numbers
    }

    pub fn constant(&mut self, text: &ConstantText) {
        for chunk in text.bytes().chunks(16) {
            let bytes = self.f.constant::<B16>(from_fn(|i| chunk.get(i).copied().unwrap_or(0)));
            let count = self.f.constant::<X>(chunk.len() as u64);
            self.write(bytes, count);
        }
    }

    /// Given the two numbers of another text. This starts new blocks.
    pub fn text(&mut self, [first, rest]: [Var<X>; 2]) {
        let f = &mut *self.f;
        let len = length(f, first);
        let longest = f.constant::<X>(SHORT_TEXT as u64);
        // Loads from anywhere if the bytes are in the numbers.
        let from = address(f, rest);
        let from = f.select_p(len, Cond::BelowEq, longest, self.start, from);
        let there = f.ldr_q(from, 0);
        let inside = f.fmov_d_x(first);
        let inside = f.ins_high(inside.cast(), rest).cast();
        let inside = f.ext_16b(inside, inside, 4);
        let is_short = f.compare_x(len, Cond::BelowEq, longest);
        let zero = f.constant::<X>(0);
        let is_short = f.sub_x(zero, is_short);
        let is_short = f.dup_2d(is_short);
        let bytes = f.select::<B16>(is_short.cast(), inside, there.cast());
        self.write(bytes, len);

        let f = &mut *self.f;
        let done = f.label();
        let len = length(f, first);
        let len = f.variable(len);
        f.branch_x_imm(len, Cond::BelowEq, 16, done);
        let from = address(f, rest);
        let (from, left) = (f.add_p_imm(from, 16), f.sub_x_imm(len, 16));
        let end = f.add_p(self.start, self.len);
        let to = f.sub_p(end, left);
        copy(f, from, to, left);
        f.place(done);
    }

    /// Anything but text, given the number that stands for it. If `present` is set, nothing is written where it's 0. This can start new
    /// blocks.
    pub fn value(&mut self, number: Var<X>, ty: Type, bounds: Bounds, present: Option<Var<X>>) {
        self.present = present;
        match ty {
            Type::Boolean => {
                let f = &mut *self.f;
                let word = |word: &[u8]| from_fn(|i| word.get(i).copied().unwrap_or(0));
                let [yes, no] = [b"true".as_slice(), b"false"].map(|text| f.constant::<X>(u64::from_le_bytes(word(text))));
                let (zero, longest) = (f.constant::<X>(0), f.constant::<X>(5));
                let bytes = f.select_x(number, Cond::Ne, zero, yes, no);
                let (bytes, count) = (f.fmov_d_x(bytes), f.sub_x(longest, number));
                self.write(bytes.cast(), count);
            }
            Type::Int32 | Type::Int64 | Type::Decimal { scale: 0, .. } => {
                let (size, most) = self.sign(number, bounds);
                self.whole(size.fixed(), most);
            }
            Type::UInt64 => {
                let first = self.f.constant::<X>(1 << 63);
                let size = self.f.eor_x(number, first);
                self.whole(size, crate::unsigned(bounds.max));
            }
            Type::Decimal { scale, .. } => {
                let (size, most) = self.sign(number, bounds);
                let one = POWERS[scale as usize];
                let whole = divide(self.f, size.fixed(), one);
                let whole = self.f.variable(whole);
                self.whole(whole.fixed(), most / one);
                let one = self.f.constant::<X>(one);
                let fraction = self.f.msub_x(whole, one, size);
                self.fraction(fraction, scale as usize);
            }
            Type::Date | Type::Timestamp | Type::TimestampNs => {
                let infinite = (infinities(ty, bounds) != [false; 2]).then(|| Infinite { number, infinity: ty.infinity().expect("it can be infinite"), done: self.f.label() });
                match ty {
                    Type::Date => self.date(number, bounds, infinite),
                    Type::Timestamp => self.timestamp(number, 6, infinite),
                    _ => self.timestamp(number, 9, infinite),
                }
                if let Some(Infinite { done, .. }) = infinite {
                    self.f.place(done);
                }
            }
            Type::Interval(IntervalKind::Time) => self.hours(number),
            Type::Interval(kind) if !kind.has_parts() => self.interval(number),
            Type::Time => self.time_of_day(number, 6),
            Type::TimeNs => self.time_of_day(number, 9),
            Type::TimestampTz(_) | Type::TimestampTzNs(_) => unreachable!("they are put together from a local time and its offset"),
            Type::Float32 | Type::Float64 => self.float(number, ty),
            Type::Small(_) | Type::Array(_) => unreachable!("another type stands for it"),
            Type::Text | Type::Blob | Type::Uuid | Type::Json | Type::List(_) | Type::Interval(_) | Type::LargeDecimal { .. } | Type::Struct(_) | Type::Map(_) => unreachable!("these have several numbers"),
        }
        self.present = None;
    }

    /// Writes the sign if there is one. Returns the number without it, and the largest one that's possible.
    fn sign(&mut self, number: Var<X>, bounds: Bounds) -> (Var<X>, u64) {
        let most = bounds.min.unsigned_abs().max(bounds.max.unsigned_abs());
        if bounds.min >= 0 {
            return (number, most);
        }
        let is_negative = self.f.lsr_x(number, 63);
        self.minus(is_negative);
        let size = self.f.abs_x(number);
        (self.f.variable(size), most)
    }

    /// Writes a minus if it's 1, and nothing if it's 0.
    pub fn minus(&mut self, is_negative: Val<X>) {
        let minus = self.f.constant::<B16>([b'-'; 16]);
        self.write(minus, is_negative);
    }

    /// A number without a sign, which is at most `most`. This can start new blocks.
    pub fn whole(&mut self, number: Val<X>, most: u64) {
        const HALF: u64 = POWERS[16];
        let last = self.f.constant::<X>(lane(15));
        if most < HALF {
            let digits = digits_of(self.f, number, most);
            return self.without_zeros(digits, last);
        }
        // More than 16 digits are rare. The others have their own piece then, and all of the last ones count.
        let (rest, certain, usual) = (self.f.variable(number), self.f.variable(last), self.f.label());
        let half = self.f.constant::<X>(HALF);
        self.f.branch_x(rest, Cond::Below, half, usual);
        // For this divisor, that's also right from 2^63 on.
        let first = divide(self.f, rest.fixed(), HALF);
        let after = self.f.msub_x(first, half, rest);
        self.f.set(rest, after);
        let all = self.f.constant::<X>(lane(0));
        self.f.set(certain, all);
        let digits = digits_of(self.f, first, most / HALF);
        self.is_empty = false;
        self.without_zeros(digits, last);
        self.f.place(usual);
        let digits = digits_of(self.f, rest.fixed(), HALF - 1);
        self.without_zeros(digits, certain.fixed());
    }

    /// Leaves out the zeros in front. The first digit that's certainly there is marked in `certain`.
    fn without_zeros(&mut self, digits: Val<B16>, certain: Val<X>) {
        let f = &mut *self.f;
        let (bytes, zeros) = (to_text(f, digits), zeros_before(f, digits, certain));
        let (table, all) = (f.constant::<P>(MOVE.as_ptr() as u64), f.constant::<X>(16));
        let places = f.ldr_q_byte(table, zeros);
        let (bytes, count) = (f.tbl_16b(bytes, places.cast()), f.sub_x(all, zeros));
        self.write(bytes, count);
    }

    /// The digits after the point, and the point itself. There are up to 18 of them.
    pub fn fraction(&mut self, number: Val<X>, count: usize) {
        /// As many as fit into a piece together with the point.
        const LAST: usize = 15;
        if count <= LAST {
            return self.form(number, POWERS[count] - 1, &[&b"."[..], &[b'0'; LAST][..count]].concat());
        }
        let number = self.f.variable(number);
        let first = divide(self.f, number.fixed(), POWERS[LAST]);
        let one = self.f.constant::<X>(POWERS[LAST]);
        let rest = self.f.msub_x(first, one, number);
        self.form(first, POWERS[count - LAST] - 1, &[&b"."[..], &[b'0'; LAST][..count - LAST]].concat());
        self.form(rest, POWERS[LAST] - 1, &[b'0'; LAST]);
    }

    /// The next 18 digits of a number that has more.
    pub fn eighteen(&mut self, number: Val<X>) {
        let number = self.f.variable(number);
        let first = divide(self.f, number.fixed(), POWERS[9]);
        let one = self.f.constant::<X>(POWERS[9]);
        let rest = self.f.msub_x(first, one, number);
        let rest = self.f.variable(rest);
        self.form(first, POWERS[9] - 1, &[b'0'; 9]);
        self.form(rest.fixed(), POWERS[9] - 1, &[b'0'; 9]);
    }

    /// A number with zeros in front until it has this many digits, or more if it needs them. If it's negative, there's a sign instead of the zeros.
    pub fn padded(&mut self, number: Var<X>, digits: u8, bounds: Bounds) {
        let (size, most) = self.sign(number, bounds);
        let f = &mut *self.f;
        let mut certain = f.constant::<X>(lane(16 - digits as u32));
        if bounds.min < 0 {
            let (last, zero) = (f.constant::<X>(lane(15)), f.constant::<X>(0));
            certain = f.select_x(number, Cond::Lt, zero, last, certain);
        }
        let digits = digits_of(f, size.fixed(), most.min(POWERS[16] - 1));
        self.without_zeros(digits, certain);
    }

    /// A digit for each 1 or 4 of the 64 bits, and no zeros in front.
    pub fn in_bits(&mut self, number: Var<X>, each: u8) {
        let f = &mut *self.f;
        // There's always at least one digit.
        let one = f.constant::<X>(1);
        let some = f.orr_x(number, one);
        let zeros = f.leading_zeros_x(some);
        let whole = f.constant::<X>(!(each as u64 - 1));
        let zeros = f.and_x(zeros, whole);
        // Then the first digit has the highest bits, which are in the first byte.
        let first = f.lsl_x_by(number, zeros);
        let first = f.rev_x(first);
        let (bytes, all) = (f.fmov_d_x(first).cast::<B16>(), f.constant::<X>(64));
        let count = f.sub_x(all, zeros);
        if each == 4 {
            let low = f.constant::<B16>([0x0f; 16]);
            let halves = [f.ushr_16b(bytes, 4), f.and(bytes, low)];
            let (digits, names) = (f.zip1_16b(halves[0], halves[1]), f.constant::<B16>(*b"0123456789abcdef"));
            let (text, count) = (f.tbl_16b(names, digits), f.lsr_x(count, 2));
            return self.write(text, count);
        }
        let mut left = count;
        for start in [0, 2, 4, 6] {
            let f = &mut *self.f;
            let (place, bits) = (f.constant::<B16>(from_fn(|i| start + i as u8 / 8)), f.constant::<B16>(from_fn(|i| 0x80 >> (i % 8))));
            let copies = f.tbl_16b(bytes, place);
            let (is_set, zero) = (f.cmtst_16b(copies, bits), f.constant::<B16>([b'0'; 16]));
            let text = f.sub_16b(zero, is_set);
            let (most, none) = (f.constant::<X>(16), f.constant::<X>(0));
            let count = f.select_x(left, Cond::Gt, most, most, left);
            let count = f.select_x(count, Cond::Lt, none, none, count);
            left = f.sub_x_imm(left, 16);
            self.write(text, count);
        }
    }

    /// The character with this number, which has to be one.
    pub fn character(&mut self, number: Var<X>) {
        let f = &mut *self.f;
        // 6 bits for each byte, with the last ones in the lowest byte. The first byte also says how many there are.
        let mut bytes = f.and_x_imm(number, Mask(BitRange { start: 0, len: 6 }));
        for (place, bits) in [(1, 6), (2, 12), (3, 18)] {
            let more = f.lsr_x(number, bits);
            let more = f.and_x_imm(more, Mask(BitRange { start: 0, len: 6 }));
            bytes = f.add_x_lsl(bytes, more, 8 * place);
        }
        let (mut marks, mut count) = (f.constant::<X>(0xf080_8080), f.constant::<X>(4));
        for (len, limit, mark) in [(3, 0x10000, 0xe0_8080), (2, 0x800, 0xc080)] {
            let (limit, mark, len) = (f.constant::<X>(limit), f.constant::<X>(mark), f.constant::<X>(len));
            marks = f.select_x(number, Cond::Below, limit, mark, marks);
            count = f.select_x(number, Cond::Below, limit, len, count);
        }
        let several = f.orr_x(bytes, marks);
        let (limit, one) = (f.constant::<X>(0x80), f.constant::<X>(1));
        let bytes = f.select_x(number, Cond::Below, limit, number.fixed(), several);
        let count = f.select_x(number, Cond::Below, limit, one, count);
        let all = f.constant::<X>(8);
        let unused = f.sub_x(all, count);
        let unused = f.lsl_x(unused, 3);
        let bytes = f.lsl_x_by(bytes, unused);
        let bytes = f.rev_x(bytes);
        let bytes = f.fmov_d_x(bytes).cast();
        self.write(bytes, count);
    }

    /// Fixed texts, and numbers with a fixed number of digits in between. All that fit into a vector become digits together, and are written together:
    ///
    /// ```text
    /// 2024 "-" 3 "-" 5 " " 7 ":" 30 → 202403050730 → "2024-03-05 07:30"
    /// ```
    pub fn form_of(&mut self, parts: &[FormPart]) {
        const MOST: usize = 16;
        let mut rest = parts;
        while !rest.is_empty() {
            let mut count = 0;
            let fits = |part: &&FormPart| {
                count += if let FormPart::Number(_, digits) = part { *digits } else { 0 };
                count <= MOST
            };
            let (parts, others) = rest.split_at(rest.iter().take_while(fits).count());
            rest = others;
            let mut form: Vec<Option<u8>> = vec![];
            for part in parts {
                match part {
                    FormPart::Text(text) => form.extend(text.iter().copied().map(Some)),
                    FormPart::Number(_, digits) => form.extend(vec![None; *digits]),
                }
            }
            let numbers: Vec<(Var<X>, usize)> = parts.iter().filter_map(|part| if let FormPart::Number(number, digits) = part { Some((*number, *digits)) } else { None }).collect();
            let digits = self.digits_of_all(&numbers);
            let mut left_out = numbers.iter().map(|(_, digits)| digits).sum();
            for form in form.chunks(16) {
                left_out -= form.iter().filter(|byte| byte.is_none()).count();
                let bytes = in_places(self.f, digits, form, left_out);
                let count = self.f.constant::<X>(form.len() as u64);
                self.write(bytes, count);
            }
        }
    }

    /// The digits of several numbers, one right after the other. The last one is the last digit.
    fn digits_of_all(&mut self, numbers: &[(Var<X>, usize)]) -> Val<B16> {
        let f = &mut *self.f;
        let mut as_one = |numbers: &[(Var<X>, usize)]| {
            let (first, others) = numbers.split_first()?;
            Some(others.iter().fold(first.0.fixed(), |before, (number, digits)| {
                let one = f.constant::<X>(POWERS[*digits]);
                f.madd_x(before, one, *number)
            }))
        };
        // Without dividing, if there are numbers with exactly 8 digits at the end.
        let digits_from = |first: usize| numbers[first..].iter().map(|(_, digits)| digits).sum::<usize>();
        let all = digits_from(0);
        if all > 8 && let Some(half) = (1..numbers.len()).find(|first| digits_from(*first) == 8) {
            let [high, low] = [&numbers[..half], &numbers[half..]].map(|part| as_one(part).expect("it isn't empty"));
            return digits(f, Some(high), low);
        }
        match as_one(numbers) {
            Some(number) => digits_of(f, number, POWERS[all] - 1),
            None => f.constant::<B16>([0; 16]),
        }
    }

    /// Writes a form where each `0` stands for the next digit of a number. The last one is its last digit.
    fn form(&mut self, number: Val<X>, most: u64, form: &[u8]) {
        let digits = digits_of(self.f, number, most);
        let bytes = in_form(self.f, digits, form, 0);
        let count = self.f.constant::<X>(form.len() as u64);
        self.write(bytes, count);
    }

    fn date(&mut self, days: Var<X>, bounds: Bounds, infinite: Option<Infinite>) {
        let f = &mut *self.f;
        let date = SingleDate::new(f, days.fixed());
        let [year, month, day] = [DateFunction::Year, DateFunction::Month, DateFunction::Day].map(|function| date.apply(f, function).expect("there's one for these"));
        let hundred = f.constant::<X>(100);
        let day = f.madd_x(month, hundred, day);
        // Years before 1 or after 9999 are rare, and need more bytes.
        let is_usual = |days: i64| (1..=9999).contains(&DateFunction::Year.apply(days));
        if is_usual(bounds.min) && is_usual(bounds.max) {
            let ten_thousand = f.constant::<X>(POWERS[4]);
            let number = f.madd_x(year, ten_thousand, day);
            return self.form(number, POWERS[8] - 1, b"0000-00-00");
        }
        let (year, day) = (f.variable(year), f.variable(day));
        let (rare, done) = (f.label(), f.label());
        let (one, all) = (f.constant::<X>(1), f.constant::<X>(9999));
        let before = f.sub_x(year, one);
        f.branch_x(before, Cond::AboveEq, all, rare);
        let ten_thousand = f.constant::<X>(POWERS[4]);
        let number = f.madd_x(year, ten_thousand, day);
        self.is_empty = false;
        self.form(number, POWERS[8] - 1, b"0000-00-00");
        self.f.jump(done);

        let was_rare = self.f.set_rare(true);
        self.f.place(rare);
        if let Some(infinite) = infinite {
            self.infinity(infinite);
        }
        // The year before 1 is 1 BC.
        let f = &mut *self.f;
        let zero = f.constant::<X>(0);
        let earlier = f.sub_x(one, year);
        let number = f.select_x(year, Cond::Le, zero, earlier, year.fixed());
        let digits = digits_of(f, number, POWERS[8] - 1);
        let four_digits = f.constant::<X>(lane(12));
        self.without_zeros(digits, four_digits);
        self.form(day.fixed(), 9999, b"-00-00");
        let f = &mut *self.f;
        let (era, len) = (f.constant::<B16>(from_fn(|i| b" (BC)".get(i).copied().unwrap_or(0))), f.constant::<X>(5));
        let count = f.select_x(year, Cond::Le, zero, len, zero);
        self.write(era, count);
        self.f.set_rare(was_rare);
        self.f.place(done);
    }

    /// Writes `infinity` or `-infinity` if it is, and nothing else then.
    fn infinity(&mut self, Infinite { number, infinity, done }: Infinite) {
        self.is_empty = false;
        let f = &mut *self.f;
        let finite = f.label();
        let (size, infinity) = (f.abs_x(number), f.constant::<X>(infinity as u64));
        f.branch_x(size, Cond::Below, infinity, finite);
        let is_negative = f.lsr_x(number, 63);
        self.minus(is_negative);
        let f = &mut *self.f;
        let (word, len) = (f.constant::<B16>(from_fn(|i| b"infinity".get(i).copied().unwrap_or(0))), f.constant::<X>(8));
        self.write(word, len);
        self.f.jump(done);
        self.f.place(finite);
    }

    /// In a unit that is a second divided by a power of ten.
    fn timestamp(&mut self, number: Var<X>, places: usize, infinite: Option<Infinite>) {
        // The first and the last days with nanoseconds aren't rare.
        if let Some(infinite) = infinite.filter(|_| places == 9) {
            self.infinity(infinite);
        }
        let day = DAY as u64 * (POWERS[places] / POWERS[6]);
        let f = &mut *self.f;
        let days = rounded_down(f, Arithmetic::Floor, number.fixed(), day as i64);
        let one_day = f.constant::<X>(day);
        let time = f.msub_x(days, one_day, number);
        let (days, time) = (f.variable(days), f.variable(time));
        let limits = if places == 6 { Type::Timestamp.limits() } else { Type::TimestampNs.limits() };
        self.date(days, Bounds::new(limits.min.div_euclid(day as i64), limits.max.div_euclid(day as i64)), infinite);

        self.clock(time.fixed(), places, b" 00:00:00.000000");
    }

    /// The time since midnight, in the same units. Broken files can have any number, whose digits are wrong then.
    fn time_of_day(&mut self, number: Var<X>, places: usize) {
        let f = &mut *self.f;
        // Whatever it is, there's only room for this many digits.
        let (all, most) = (f.constant::<X>(POWERS[places + 6] - 1), f.constant::<X>(DAY as u64 * (POWERS[places] / POWERS[6])));
        let number = f.select_x(number, Cond::BelowEq, most, number.fixed(), all);
        self.clock(number, places, b"00:00:00.000000");
    }

    /// The hours, minutes, seconds and what comes after them. `form` is what it looks like with microseconds.
    fn clock(&mut self, time: Val<X>, places: usize, form: &[u8]) {
        let second = POWERS[places];
        let f = &mut *self.f;
        let mut split = |number: Val<X>, by: u64| {
            let quotient = divide(f, number, by);
            let one = f.constant::<X>(by);
            (quotient, f.msub_x(quotient, one, number))
        };
        let (seconds, fraction) = split(time, second);
        let (hours, rest) = split(seconds, 3600);
        let (minutes, seconds) = split(rest, 60);
        let hundred = f.constant::<X>(100);
        let minutes = f.madd_x(hours, hundred, minutes);
        // Not all of the zeros at the end count.
        let zeros_after = move |f: &mut Builder, digits: Val<B16>, with_all: usize, without: usize| {
            let zeros = zeros_after(f, digits);
            let (all, most, least) = (f.constant::<X>(with_all as u64), f.constant::<X>(places as u64), f.constant::<X>(without as u64));
            let count = f.sub_x(all, zeros);
            f.select_x(zeros, Cond::AboveEq, most, least, count)
        };
        let one_second = f.constant::<X>(second);
        let whole = form.len() - b".000000".len();
        if places == 6 {
            // All of them are 12 digits, which fit into one piece.
            let low = f.madd_x(seconds, one_second, fraction);
            let digits = digits(f, Some(minutes), low);
            let bytes = in_form(f, digits, form, 0);
            let count = zeros_after(f, digits, form.len(), whole);
            return self.write(bytes, count);
        }
        let number = f.madd_x(minutes, hundred, seconds);
        let number = f.madd_x(number, one_second, fraction);
        let digits = digits_of(f, number, POWERS[15] - 1);
        let time = in_form(f, digits, &form[..whole], places);
        let after = in_form(f, digits, b".000000000", 0);
        let count = zeros_after(f, digits, 10, 0);
        let len = f.constant::<X>(whole as u64);
        self.write(time, len);
        self.write(after, count);
    }

    /// A number of microseconds, such as `-1 day -02:03:04.5`. What's 0 is left out, unless all of it is.
    fn interval(&mut self, number: Var<X>) {
        const SECOND: u64 = POWERS[6];
        let around = self.present;
        let f = &mut *self.f;
        let zero = f.constant::<X>(0);
        let (is_negative, size) = (f.lsr_x(number, 63), f.abs_x(number));
        let day = f.constant::<X>(DAY as u64);
        let days = divide(f, size, DAY as u64);
        let time = f.msub_x(days, day, size);
        let (is_long, is_whole) = (f.compare_x(time, Cond::Ne, zero), f.compare_x(days, Cond::Eq, zero));
        let has_time = f.orr_x(is_long, is_whole);
        let has_time = around.map_or(has_time, |around| f.and_x(has_time, around));
        let has_time = f.variable(has_time);

        self.counted([is_negative, days], b" days", is_long);

        self.present = Some(has_time);
        self.minus(is_negative);
        let f = &mut *self.f;
        let seconds = divide(f, time, SECOND);
        let one_second = f.constant::<X>(SECOND);
        let fraction = f.msub_x(seconds, one_second, time);
        let minutes = divide(f, seconds, 60);
        let sixty = f.constant::<X>(60);
        let second = f.msub_x(minutes, sixty, seconds);
        let hours = divide(f, minutes, 60);
        let minute = f.msub_x(hours, sixty, minutes);
        let hundred = f.constant::<X>(100);
        let high = f.madd_x(hours, hundred, minute);
        let low = f.madd_x(second, one_second, fraction);
        let digits = digits(f, Some(high), low);
        let bytes = in_form(f, digits, b"00:00:00.000000", 0);
        let zeros = zeros_after(f, digits);
        let (all, without) = (f.constant::<X>(15), f.constant::<X>(8));
        let len = f.sub_x(all, zeros);
        let most = f.constant::<X>(6);
        let len = f.select_x(zeros, Cond::AboveEq, most, without, len);
        self.write(bytes, len);
        self.present = around;
    }

    /// How many of something there are, given whether that's negative, and its size. Nothing if it's 0. The last letter of the name is only there if there are several, and there's a
    /// space if something comes after it.
    fn counted(&mut self, [is_negative, size]: [Val<X>; 2], name: &[u8], has_more: Val<X>) {
        let around = self.present;
        let f = &mut *self.f;
        let zero = f.constant::<X>(0);
        let is_there = f.compare_x(size, Cond::Ne, zero);
        let is_there = around.map_or(is_there, |around| f.and_x(is_there, around));
        self.present = Some(f.variable(is_there));
        self.minus(is_negative);
        let (all, last) = (digits_of(self.f, size, POWERS[16] - 1), self.f.constant::<X>(lane(15)));
        self.without_zeros(all, last);
        let f = &mut *self.f;
        let are_several = f.compare_x_imm(size, Cond::Ne, 1);
        let (bytes, len) = (f.constant::<B16>(from_fn(|i| name.get(i).copied().unwrap_or(0))), f.constant::<X>(name.len() as u64 - 1));
        let len = f.add_x(len, are_several);
        self.write(bytes, len);
        let space = self.f.constant::<B16>([b' '; 16]);
        self.write(space, has_more);
        self.present = around;
    }

    /// Months, days and microseconds, such as `1 year 2 months -3 days 26:00:00`. What's 0 is left out, unless all of it is.
    pub fn interval_parts(&mut self, [months, days, micros]: [Val<X>; 3]) {
        let f = &mut *self.f;
        let zero = f.constant::<X>(0);
        let [months, days] = [months, days].map(|count| [f.lsr_x(count, 63), f.abs_x(count)]);
        let (years, twelve) = (divide(f, months[1], 12), f.constant::<X>(12));
        let rest = f.msub_x(years, twelve, months[1]);
        let [has_years, has_months, has_days, has_time] = [years, rest, days[1], micros].map(|count| f.compare_x(count, Cond::Ne, zero));
        let after_months = f.orr_x(has_days, has_time);
        let after_years = f.orr_x(has_months, after_months);
        let has_any = f.orr_x(has_years, after_years);
        let is_nothing = f.compare_x(has_any, Cond::Eq, zero);
        let shows_time = f.orr_x(has_time, is_nothing);
        let (shows_time, micros) = (f.variable(shows_time), f.variable(micros));
        self.counted([months[0], years], b" years", after_years);
        self.counted([months[0], rest], b" months", after_months);
        self.counted(days, b" days", has_time);
        self.present = Some(shows_time);
        self.hours(micros);
        self.present = None;
    }

    /// A number of microseconds as nothing but time, such as `-26:03:04.5`. There are at least two digits for the hours.
    fn hours(&mut self, number: Var<X>) {
        let f = &mut *self.f;
        let (is_negative, size) = (f.lsr_x(number, 63), f.abs_x(number));
        let mut split = |number: Val<X>, by: u64| {
            let quotient = divide(f, number, by);
            let one = f.constant::<X>(by);
            (quotient, f.msub_x(quotient, one, number))
        };
        let (hours, rest) = split(size, 3600 * POWERS[6]);
        let (minutes, micros) = split(rest, 60 * POWERS[6]);
        let one_minute = f.constant::<X>(POWERS[8]);
        let low = f.madd_x(minutes, one_minute, micros);
        let (hours, low) = (f.variable(hours), f.variable(low));
        self.minus(is_negative);
        let (all, last_two) = (digits_of(self.f, hours.fixed(), POWERS[16] - 1), self.f.constant::<X>(lane(14)));
        self.without_zeros(all, last_two);
        let f = &mut *self.f;
        let digits = digits_of(f, low.fixed(), POWERS[10] - 1);
        let bytes = in_form(f, digits, b":00:00.000000", 0);
        // Not all of the zeros at the end count.
        let zeros = zeros_after(f, digits);
        let (all, most, without) = (f.constant::<X>(13), f.constant::<X>(6), f.constant::<X>(6));
        let len = f.sub_x(all, zeros);
        let len = f.select_x(zeros, Cond::AboveEq, most, without, len);
        self.write(bytes, len);
    }

    /// With as few digits as it takes to get the same float back, and as close to it as possible. This starts new blocks.
    fn float(&mut self, number: Var<X>, ty: Type) {
        let float = if ty == Type::Float32 { Layout { fraction: 23, exponent: 8 } } else { Layout { fraction: 52, exponent: 11 } };
        let f = &mut *self.f;
        let sign = float.fraction + float.exponent;
        let is_negative = f.ubfx_x(number, BitRange { start: sign, len: 1 });
        let size = f.and_x_imm(number, Mask(BitRange { start: 0, len: sign }));
        let size = f.variable(size);
        self.minus(is_negative);

        let f = &mut *self.f;
        let (unusual, format, done) = (f.label(), f.label(), f.label());
        let infinity = f.constant::<X>(((1 << float.exponent) - 1) << float.fraction);
        f.branch_x(size, Cond::AboveEq, infinity, unusual);
        // The digits as a single number, and by which power of ten they have to be multiplied.
        let (digits, power) = (f.uninitialized::<X>(), f.uninitialized::<X>());
        let wide = f.fmov_d_x(size);
        let wide: Val<D2> = if ty == Type::Float32 { f.fcvtl_2d(wide.cast::<S4>()) } else { wide.cast() };
        // Whole numbers that a float can have exactly are their own digits.
        let without = f.frintz_2d(wide);
        let is_whole = f.fcmeq_2d(without, wide);
        let integer = f.fcvtzs_2d(wide);
        let (is_whole, integer) = (f.fmov_x_d(is_whole.cast()), f.fmov_x_d(integer.cast()));
        let first_large = f.constant::<X>(1 << (float.fraction + 1));
        let is_small = f.compare_x(integer, Cond::Below, first_large);
        let is_whole = f.and_x(is_whole, is_small);
        let zero = f.constant::<X>(0);
        f.set(digits, integer);
        f.set(power, zero);
        f.branch_not_zero(is_whole, format);
        f.place_here();
        let (shortest, exponent) = shortest(f, size, float);
        f.set(digits, shortest);
        f.set(power, exponent);
        f.place(format);
        self.format(digits, power, done);

        let was_rare = self.f.set_rare(true);
        self.f.place(unusual);
        let f = &mut *self.f;
        let word = |word: &[u8; 3]| u32::from_le_bytes([word[0], word[1], word[2], 0]) as u64;
        let (nan, inf) = (f.constant::<X>(word(b"nan")), f.constant::<X>(word(b"inf")));
        let bytes = f.select_x(size, Cond::Eq, infinity, inf, nan);
        let (bytes, count) = (f.fmov_d_x(bytes), f.constant::<X>(3));
        self.write(bytes.cast(), count);
        self.f.set_rare(was_rare);
        self.f.place(done);
    }

    /// Writes some digits, multiplied by a power of ten. Jumps to `done`, or continues there.
    fn format(&mut self, digits: Var<X>, power: Var<X>, done: backend::Label) {
        let f = &mut *self.f;
        // Always as 17 digits, with zeros at the end. For 0, that's a single one.
        let one = f.constant::<X>(1);
        let size = f.orr_x(digits, one);
        let zeros = f.leading_zeros_x(size);
        let (all, log) = (f.constant::<X>(64), f.constant::<X>(1233));
        let bits = f.sub_x(all, zeros);
        let guess = f.mul_x(bits, log);
        let guess = f.lsr_x(guess, 12);
        let powers = f.constant::<P>(POWERS_OF_TEN.as_ptr() as u64);
        let limit = f.ldr_x_at(powers, guess);
        let is_more = f.compare_x(size, Cond::AboveEq, limit);
        let count = f.add_x(guess, is_more);
        let most = f.constant::<X>(17);
        let missing = f.sub_x(most, count);
        let factor = f.ldr_x_at(powers, missing);
        let number = f.mul_x(digits, factor);
        // The power of ten of the first digit.
        let exponent = f.add_x(power, count);
        let exponent = f.sub_x_imm(exponent, 1);
        let exponent = f.variable(exponent);

        // The first digit, and all others.
        const FIRST: u64 = POWERS[16];
        let first = divide(f, number, FIRST);
        let one = f.constant::<X>(FIRST);
        let rest = f.msub_x(first, one, number);
        let rest = digits_of(f, rest, FIRST - 1);
        let (first, rest) = (f.dup_16b(first), f.variable(rest));
        let first = to_text(f, first);
        let first = f.variable(first);
        // How many of the others count.
        let zeros = zeros_after(f, rest.fixed());
        let sixteen = f.constant::<X>(16);
        let others = f.sub_x(sixteen, zeros);
        let others = f.variable(others);

        let (small, scientific) = (f.label(), f.label());
        let four = f.constant::<X>(4);
        let place = f.add_x(exponent, four);
        let twenty = f.constant::<X>(20);
        f.branch_x(place, Cond::AboveEq, twenty, scientific);
        let zero = f.constant::<X>(0);
        f.branch_x(exponent, Cond::Lt, zero, small);

        // `123.45`: digits up to the point, and then the others, or a zero.
        self.is_empty = false;
        let f = &mut *self.f;
        let rest_text = to_text(f, rest.fixed());
        let start = f.ext_16b(first, rest_text, 15);
        let count = f.add_x_imm(exponent, 1);
        self.write(start, count);
        self.point();
        let f = &mut *self.f;
        let rest_text = to_text(f, rest.fixed());
        let table = f.constant::<P>(MOVE.as_ptr() as u64);
        let places = f.ldr_q_byte(table, exponent);
        let after = f.tbl_16b(rest_text, places.cast());
        let one = f.constant::<X>(1);
        let count = f.sub_or_zero_x(others, exponent);
        let count = f.select_x(count, Cond::Eq, zero, one, count);
        self.write(after, count);
        self.f.jump(done);

        // `0.00012345`: up to three zeros after the point, and then all digits.
        self.f.place(small);
        let f = &mut *self.f;
        let zeros = f.constant::<B16>(from_fn(|i| if i == 1 { b'.' } else { b'0' }));
        let one = f.constant::<X>(1);
        let count = f.sub_x(one, exponent);
        self.write(zeros, count);
        let f = &mut *self.f;
        let rest_text = to_text(f, rest.fixed());
        let start = f.ext_16b(first, rest_text, 15);
        let (all, sixteen) = (f.add_x_imm(others, 1), f.constant::<X>(16));
        let count = f.select_x(all, Cond::Above, sixteen, sixteen, all);
        self.write(start, count);
        let f = &mut *self.f;
        let rest_text = to_text(f, rest.fixed());
        let last = f.ext_16b(rest_text, rest_text, 15);
        let count = f.lsr_x(others, 4);
        self.write(last, count);
        self.f.jump(done);

        // `1.2345e+67`
        self.f.place(scientific);
        let one = self.f.constant::<X>(1);
        self.write(first.fixed(), one);
        let f = &mut *self.f;
        let point = f.constant::<B16>([b'.'; 16]);
        let has_others = f.compare_x_imm(others, Cond::Ne, 0);
        self.write(point, has_others);
        let rest_text = to_text(self.f, rest.fixed());
        self.write(rest_text, others.fixed());
        let f = &mut *self.f;
        let [plus, minus] = [b"e+", b"e-"].map(|sign| f.constant::<X>(u16::from_le_bytes(*sign) as u64));
        let sign = f.select_x(exponent, Cond::Lt, zero, minus, plus);
        let (sign, two) = (f.fmov_d_x(sign), f.constant::<X>(2));
        self.write(sign.cast(), two);
        let size = self.f.abs_x(exponent);
        let digits = digits_of(self.f, size, 999);
        let two_digits = self.f.constant::<X>(lane(14));
        self.without_zeros(digits, two_digits);
        self.f.jump(done);
    }

    fn point(&mut self) {
        let (point, one) = (self.f.constant::<B16>([b'.'; 16]), self.f.constant::<X>(1));
        self.write(point, one);
    }
}

/// The digits of a number below 10^16, from the first one on, with zeros in front.
fn digits_of(f: &mut Builder, number: Val<X>, most: u64) -> Val<B16> {
    if most < POWERS[8] {
        return digits(f, None, number);
    }
    let high = divide(f, number, POWERS[8]);
    let half = f.constant::<X>(POWERS[8]);
    let low = f.msub_x(high, half, number);
    digits(f, Some(high), low)
}

/// The same, given each half as a number with 8 digits. Every step splits all numbers into two with half as many digits.
fn digits(f: &mut Builder, high: Option<Val<X>>, low: Val<X>) -> Val<B16> {
    let high = match high {
        Some(high) => f.fmov_d_x(high).cast(),
        None => f.constant::<D2>([0; 2]),
    };
    let eights = f.ins_high(high, low);
    // Multiplies with 2^40 / 10^4, rounded up.
    let (narrow, inverse) = (f.uzp1_4s(eights.cast(), eights.cast()), f.constant::<S4>([109_951_163; 4]));
    let products = f.umull_2d(narrow, inverse);
    let quotients: Val<S4> = f.sshr_2d(products, 40).cast();
    let by = f.constant::<S4>([10_000; 4]);
    let before = f.mul_4s(quotients, by);
    let rests = f.sub_4s(eights.cast(), before);
    let fours = f.trn1_4s(quotients, rests);

    // The quotient is in the low half of the result, and the rest in the high one: `q + (n - 100 * q) * 2^16`.
    let inverse = f.constant::<S4>([5243; 4]);
    let quotients = f.mul_4s(fours, inverse);
    let quotients = f.ushr_4s(quotients, 19);
    let (by, shift) = (f.constant::<S4>([(100 << 16) - 1; 4]), f.constant::<S4>([16; 4]));
    let (all, before) = (f.ushl_4s(fours, shift), f.mul_4s(quotients, by));
    let twos = f.sub_4s(all, before);

    // The same with 16 bits. Shifting moves some bits between the lanes, which don't belong there.
    let inverse = f.constant::<H8>([103; 8]);
    let quotients = f.mul_8h(twos.cast(), inverse);
    let (quotients, inside) = (f.ushr_4s(quotients.cast(), 10), f.constant::<S4>([0x000f_000f; 4]));
    let quotients: Val<S4> = f.and(quotients, inside);
    let (by, shift) = (f.constant::<H8>([(10 << 8) - 1; 8]), f.constant::<S4>([8; 4]));
    let (all, before) = (f.ushl_4s(twos, shift), f.mul_8h(quotients.cast(), by));
    f.sub_4s(all, before.cast()).cast()
}

fn to_text(f: &mut Builder, digits: Val<B16>) -> Val<B16> {
    let zeros = f.constant::<B16>([b'0'; 16]);
    f.orr(digits, zeros)
}

/// Four bits for each digit that isn't 0.
fn others(f: &mut Builder, digits: Val<B16>) -> Val<X> {
    let others = f.cmtst_16b(digits, digits);
    let bits = f.nibbles_16b(others);
    f.fmov_x_d(bits)
}

/// How many zeros there are before the first digit that isn't one, or that's certainly there.
fn zeros_before(f: &mut Builder, digits: Val<B16>, certain: Val<X>) -> Val<X> {
    let others = others(f, digits);
    let others = f.orr_x(others, certain);
    let zeros = f.trailing_zeros_x(others);
    f.lsr_x(zeros, 2)
}

/// How many there are at the end. That can be all 16.
fn zeros_after(f: &mut Builder, digits: Val<B16>) -> Val<X> {
    let others = others(f, digits);
    let zeros = f.leading_zeros_x(others);
    f.lsr_x(zeros, 2)
}

/// Puts digits in place of the zeros in a form. The last one is the last digit, apart from some that are left out.
fn in_form(f: &mut Builder, digits: Val<B16>, form: &[u8], left_out: usize) -> Val<B16> {
    let places: Vec<Option<u8>> = form.iter().map(|byte| Some(*byte).filter(|byte| *byte != b'0')).collect();
    in_places(f, digits, &places, left_out)
}

/// The same for a form where a digit comes wherever there's nothing else.
fn in_places(f: &mut Builder, digits: Val<B16>, form: &[Option<u8>], left_out: usize) -> Val<B16> {
    let mut next = 16 - left_out - form.iter().filter(|byte| byte.is_none()).count();
    let places: [u8; 16] = from_fn(|i| {
        if form.get(i) != Some(&None) {
            return 0xff;
        }
        next += 1;
        next as u8 - 1
    });
    let (places, form) = (f.constant::<B16>(places), f.constant::<B16>(from_fn(|i| form.get(i).map_or(0, |byte| byte.unwrap_or(b'0')))));
    let digits = f.tbl_16b(digits, places);
    f.orr(digits, form)
}

/// How many bits a float has for each of its parts.
#[derive(Clone, Copy)]
struct Layout {
    fraction: u32,
    exponent: u32,
}

/// The powers of ten that [`shortest`] needs.
const SMALLEST_POWER: i32 = -292;
const LARGEST_POWER: i32 = 324;

/// For each of them, the first 128 bits, first the high half. They are rounded up, and the very first bit is 1.
static LARGE_POWERS: [[u64; 2]; (LARGEST_POWER - SMALLEST_POWER + 1) as usize] = {
    let mut powers = [[0; 2]; (LARGEST_POWER - SMALLEST_POWER + 1) as usize];
    // One after the other, with 256 bits. What's cut off after that never changes the first 128.
    let mut power = [0, 0, 0, 1 << 63];
    let mut exponent = 0;
    while exponent <= LARGEST_POWER {
        powers[(exponent - SMALLEST_POWER) as usize] = rounded_up(power);
        (power, exponent) = (times_ten(power), exponent + 1);
    }
    (power, exponent) = ([0, 0, 0, 1 << 63], 0);
    while exponent > SMALLEST_POWER {
        (power, exponent) = (divided_by_ten(power), exponent - 1);
        powers[(exponent - SMALLEST_POWER) as usize] = rounded_up(power);
    }
    powers
};

/// The first 128 of 256 bits, whose lowest ones come first.
const fn rounded_up([lowest, low, high, highest]: [u64; 4]) -> [u64; 2] {
    let first = ((highest as u128) << 64 | high as u128) + ((low | lowest) > 0) as u128;
    [(first >> 64) as u64, first as u64]
}

/// As floats do it: the very first bit is 1 again afterwards.
const fn times_ten(mut power: [u64; 4]) -> [u64; 4] {
    let (mut carry, mut i) = (0u64, 0);
    while i < 4 {
        let product = power[i] as u128 * 10 + carry as u128;
        (power[i], carry) = (product as u64, (product >> 64) as u64);
        i += 1;
    }
    let bits = 64 - carry.leading_zeros();
    i = 0;
    while i < 4 {
        power[i] = power[i] >> bits | (if i < 3 { power[i + 1] } else { carry }) << (64 - bits);
        i += 1;
    }
    power
}

const fn divided_by_ten(mut power: [u64; 4]) -> [u64; 4] {
    let (mut rest, mut i) = (0u128, 4);
    while i > 0 {
        i -= 1;
        let part = rest << 64 | power[i] as u128;
        (power[i], rest) = ((part / 10) as u64, part % 10);
    }
    let bits = power[3].leading_zeros();
    i = 4;
    while i > 0 {
        i -= 1;
        power[i] = power[i] << bits | (if i > 0 { power[i - 1] } else { 0 }) >> (64 - bits);
    }
    power
}

/// The number with the fewest digits that is closest to a float among all that are rounded to it, and the power of ten to multiply it
/// with. There can still be zeros at the end. The float isn't 0, and has no sign.
///
/// That's from "The Schubfach way to render doubles" by Raffaello Giulietti. All candidates are next to each other, and calculating the
/// float and both ends of what's rounded to it with 128 bits of a power of ten is always enough to pick the right one.
fn shortest(f: &mut Builder, size: Var<X>, Layout { fraction, exponent }: Layout) -> (Val<X>, Val<X>) {
    let bias = (1u64 << (exponent - 1)) - 1 + fraction as u64;
    let (zero, one) = (f.constant::<X>(0), f.constant::<X>(1));
    let mantissa = f.and_x_imm(size, Mask(BitRange { start: 0, len: fraction }));
    let stored = f.lsr_x(size, fraction as usize);
    // The first bit isn't stored, unless the number is tiny.
    let first = f.constant::<X>(1 << fraction);
    let first = f.select_x(stored, Cond::Eq, zero, zero, first);
    let c = f.orr_x(mantissa, first);
    let e = f.select_x(stored, Cond::Eq, zero, one, stored);
    let bias = f.constant::<X>(bias);
    let q = f.sub_x(e, bias);
    // After a power of two, floats are twice as far away from each other as before it.
    let is_power = f.compare_x(mantissa, Cond::Eq, zero);
    let has_smaller = f.compare_x_imm(stored, Cond::Above, 1);
    let is_closer = f.and_x(is_power, has_smaller);
    let is_odd = f.and_x_imm(c, Mask(BitRange { start: 0, len: 1 }));

    // `k = floor(log10(2^q))`, or of three quarters of that, and `h` is what's left for a shift.
    let (log, less) = (f.constant::<X>(1_262_611), f.constant::<X>(524_031));
    let less = f.select_x(is_closer, Cond::Ne, zero, less, zero);
    let k = f.mul_x(q, log);
    let k = f.sub_x(k, less);
    let k = f.asr_x(k, 22);
    let log = f.constant::<X>(1_741_647);
    let minus_k = f.sub_x(zero, k);
    let h = f.mul_x(minus_k, log);
    let h = f.asr_x(h, 19);
    let h = f.add_x(h, q);
    let h = f.add_x_imm(h, 1);
    let table = f.constant::<P>(LARGE_POWERS.as_ptr() as u64);
    let smallest = f.constant::<X>(-SMALLEST_POWER as u64);
    let row = f.add_x(minus_k, smallest);
    let row = f.add_p_scaled(table, row, 4);
    let (high, low) = f.ldp_x(row, 0);

    // Four times the float, and both ends. If the exact result is between two numbers, the odd one stands for it.
    let c = f.lsl_x(c, 2);
    let (left, right) = (f.sub_x_imm(c, 2), f.add_x_imm(c, 2));
    let left = f.add_x(left, is_closer);
    let [left, middle, right] = [left, c, right].map(|number| {
        let number = f.lsl_x_by(number, h);
        let (a, b, c) = (f.umulh_x(low, number), f.mul_x(high, number), f.umulh_x(high, number));
        let (sum, carry) = f.add_x_carry(a, b);
        let result = f.add_x(c, carry);
        let is_between = f.compare_x_imm(sum, Cond::Above, 1);
        f.orr_x(result, is_between)
    });
    // The ends are only rounded to it if it's even.
    let (left, right) = (f.add_x(left, is_odd), f.sub_x(right, is_odd));

    let s = f.lsr_x(middle, 2);
    let s4 = f.lsl_x(s, 2);
    let is_within = |f: &mut Builder, below: Val<X>, step: usize| {
        let above = f.add_x_imm(below, step);
        [f.compare_x(left, Cond::BelowEq, below), f.compare_x(above, Cond::BelowEq, right)]
    };
    // With one digit less, at most one of the two next to it can be right.
    let tenth = divide(f, s, 10);
    let forty = f.constant::<X>(40);
    let below = f.mul_x(tenth, forty);
    let [is_down, is_up] = is_within(f, below, 40);
    let is_one = f.eor_x(is_down, is_up);
    let has_more = f.compare_x_imm(s, Cond::AboveEq, 10);
    let is_shorter = f.and_x(is_one, has_more);
    let shorter = f.add_x(tenth, is_up);
    // Otherwise, the closest one, unless only the other one is right.
    let [is_down, is_up] = is_within(f, s4, 4);
    let is_one = f.eor_x(is_down, is_up);
    let rest = f.sub_x(middle, s4);
    let last = f.and_x_imm(s, Mask(BitRange { start: 0, len: 1 }));
    let rest = f.add_x(rest, last);
    let is_closer_up = f.compare_x_imm(rest, Cond::Above, 2);
    let more = f.select_x(is_one, Cond::Ne, zero, is_up, is_closer_up);
    let longer = f.add_x(s, more);
    (f.select_x(is_shorter, Cond::Ne, zero, shorter, longer), f.add_x(k, is_shorter))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first 128 bits, rounded up from the exact number.
    fn power_of_ten(exponent: i32) -> [u64; 2] {
        // The largest digits come last, each of which has 32 bits.
        let mut power = vec![1u32];
        for _ in 0..exponent.unsigned_abs() {
            let mut carry = 0;
            for digit in &mut power {
                let product = *digit as u64 * 10 + carry;
                (*digit, carry) = (product as u32, product >> 32);
            }
            power.extend((carry > 0).then_some(carry as u32));
        }
        let bit = |bit: usize| power.get(bit / 32).copied().unwrap_or(0) >> (bit % 32) & 1;
        let bits = power.len() * 32 - power.last().expect("it isn't empty").leading_zeros() as usize;
        let split = |number: u128| [(number >> 64) as u64, number as u64];
        if exponent >= 0 {
            let first = (0..128).fold(0u128, |number, i| number << 1 | if i < bits { bit(bits - 1 - i) as u128 } else { 0 });
            let is_exact = bits <= 128 || (0..bits - 128).all(|i| bit(i) == 0);
            return split(first + !is_exact as u128);
        }
        // `1 / power`, one bit after the other. The rest is always smaller than the power, so the first bit is set right away once it's twice as
        // large.
        let mut rest = vec![0u32; power.len() + 1];
        rest[(bits - 1) / 32] = 1 << ((bits - 1) % 32);
        power.push(0);
        let mut quotient = 0u128;
        for _ in 0..128 {
            let mut carry = 0;
            for digit in &mut rest {
                (*digit, carry) = (*digit << 1 | carry, *digit >> 31);
            }
            let is_larger = rest.iter().rev().cmp(power.iter().rev()).is_ge();
            if is_larger {
                let mut borrow = 0i64;
                for (digit, other) in rest.iter_mut().zip(&power) {
                    let difference = *digit as i64 - *other as i64 + borrow;
                    (*digit, borrow) = (difference as u32, difference >> 32);
                }
            }
            quotient = quotient << 1 | is_larger as u128;
        }
        split(quotient + 1)
    }

    #[test]
    fn powers_of_ten_are_exact() {
        for (power, exponent) in LARGE_POWERS.iter().zip(SMALLEST_POWER..) {
            assert_eq!(*power, power_of_ten(exponent), "10^{exponent}");
        }
    }
}
