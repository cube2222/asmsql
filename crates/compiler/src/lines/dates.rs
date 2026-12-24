//! Dates such as `1994-01-31`.

use super::{Rows, nibbles, skip_quote};
use crate::Type;
use backend::{B16, BitRange, Cond, Function, Mask, P, X};
use std::ops::Range;

/// The length of a date.
const LEN: usize = 10;

/// For each month from 0 to 127, and that again for years with 366 days: how many days there are in it, and from bit 8 on, in
/// all months before. Months that don't exist have none.
static MONTHS: [u32; 256] = {
    let mut table = [0; 256];
    let mut leap = 0;
    while leap < 2 {
        let days = [31, 28 + leap, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let (mut month, mut before) = (0, 0);
        while month < 12 {
            table[leap as usize * 128 + month + 1] = before << 8 | days[month];
            before += days[month];
            month += 1;
        }
        leap += 1;
    }
    table
};

/// The number of days from the end of year 0 to 1970-01-01, plus one because days start at 1.
const START: u64 = 719_163;

pub fn memory() -> Range<usize> {
    let range = MONTHS.as_ptr_range();
    range.start as usize..range.end as usize
}

pub fn dates() -> Function {
    let (mut rows, at) = Rows::new();
    let f = &mut rows.f;
    let (at, quoted) = skip_quote(f, at);
    let is_digit = |i: usize| i < LEN && i != 4 && i != 7;
    // What's subtracted from each character, and the most that can be left.
    let from = f.constant::<B16>(std::array::from_fn(|i| if is_digit(i) { b'0' } else { b'-' }));
    let most = f.constant::<B16>(std::array::from_fn(|i| if is_digit(i) { 9 } else if i < LEN { 0 } else { 0xff }));
    let bytes = f.ldr_q(at, 0);
    let digits = f.sub_16b(bytes.cast(), from);
    let wrong = f.cmhi_16b(digits, most);
    let wrong = nibbles(f, wrong);
    let has_form = f.compare_x_imm(wrong, Cond::Eq, 0);

    let places = f.constant::<B16>([0, 1, 2, 3, 5, 6, 8, 9, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    let digits = f.tbl_16b(digits, places);
    let tens = f.constant::<B16>(std::array::from_fn(|i| if i % 2 == 0 { 10 } else { 1 }));
    let scaled = f.mul_16b(digits, tens);
    let pairs = f.uaddlp_8h(scaled);
    let pairs = f.fmov_x_d(pairs.cast());
    let [century, year, month, day] = [0, 16, 32, 48].map(|start| f.ubfx_x(pairs, BitRange { start, len: 16 }));

    // Only every fourth century has a year with 366 days at its start.
    let zero = f.constant::<X>(0);
    let decides = f.select_x(year, Cond::Eq, zero, century, year);
    let rest = f.and_x_imm(decides, Mask(BitRange { start: 0, len: 2 }));
    let is_leap = f.compare_x_imm(rest, Cond::Eq, 0);
    let month = f.and_x_imm(month, Mask(BitRange { start: 0, len: 7 }));
    let row = f.add_x_lsl(month, is_leap, 7);
    let months = f.constant::<P>(MONTHS.as_ptr() as u64);
    let month = f.ldr_w_at(months, row);
    let longest = f.and_x_imm(month, Mask(BitRange { start: 0, len: 8 }));
    let before = f.lsr_x(month, 8);

    // The years before this one.
    let hundred = f.constant::<X>(100);
    let year = f.madd_x(century, hundred, year);
    let years = f.sub_x_imm(year, 1);
    let inverse = f.constant::<X>(5243);
    let centuries = f.mul_x(years, inverse);
    let centuries = f.lsr_x(centuries, 19);
    let days_in_year = f.constant::<X>(365);
    let days = f.mul_x(years, days_in_year);
    let fourths = f.lsr_x(years, 2);
    let days = f.add_x(days, fourths);
    let days = f.sub_x(days, centuries);
    let fourths = f.lsr_x(centuries, 2);
    let days = f.add_x(days, fourths);
    let days = f.add_x(days, before);
    let days = f.add_x(days, day);
    let start = f.constant::<X>(START);
    let days = f.sub_x(days, start);

    let day_before = f.sub_x_imm(day, 1);
    let has_day = f.compare_x(day_before, Cond::Below, longest);
    let has_year = f.compare_x_imm(year, Cond::Ne, 0);
    let exists = f.and_x(has_day, has_year);
    let exists = f.and_x(exists, has_form);
    let end = f.add_p_imm(at, LEN);
    let ends = rows.ends_at(end, quoted);
    let is_usual = rows.f.and_x(ends, exists);
    rows.finish(days, is_usual, Type::Date).finish()
}
