//! Kernels that turn the lists of some rows into rows of their own:
//!
//! ```text
//! row 0: [7, 8]   row 1: []   row 2: [9, NULL]    →    rows 0 0 2 2, values 7 8 9 NULL
//! ```
//!
//! They stop when there are as many as wanted, and go on from there the next time. So a list can have any number of values.
//!
//! For `generate_series`, there are no lists. Its values are calculated right here.

use crate::{
    Arithmetic, Bounds, Bytes, ColumnType, TextVars, Type, Zone,
    calendar::{DAY, DateFunction, length_of_day},
    generate::{calendar::{of_date, start_of_any_month}, division::{divide, rounded_down}},
    lists::{ListVars, add_entries, bit, entry_width, write_series},
    text::text_at,
};
use kernels::generate::lines::dates::offset;
use backend::{B16, Builder, Cond, D2, Function, P, S4, Val, Var, X};
use std::{mem::offset_of, ops::Range};

/// Up to this many bytes are written after the last value, and the same number of rows and of [`UnnestState::present`].
pub const UNNEST_SLACK: usize = 64;

/// Where the kernels are, and what they write.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UnnestState {
    /// A list for each row, and how many rows there are. It must be possible to read [`TEXT_SLACK`](crate::TEXT_SLACK) bytes after the last one.
    pub lists: *const Bytes,
    pub rows: usize,
    /// How often each row comes. If that's more than its list has, the others are null. Only if the kernel is `padded`.
    pub counts: *const u32,
    /// The next row, and how many of its values were there already.
    pub row: usize,
    pub done: usize,
    /// How many values there's room for.
    pub most: usize,
    /// The row of each value, the values, and a byte for each of them that's 1, or 0 if it's null.
    pub parents: *mut u32,
    pub values: *mut u8,
    pub present: *mut u8,
    /// Isn't 0 if any of them may be null.
    pub has_nulls: u64,
}

/// Returns how many values it wrote. If there's room for more, these were the last ones.
pub type UnnestFn = unsafe extern "C" fn(*mut UnnestState) -> usize;

/// The memory that the kernels read apart from that.
pub fn memory() -> Range<usize> {
    crate::text::constants()
}

/// The kernel for lists with values of this type.
pub fn unnest(of: Type, padded: bool) -> Function {
    let (width, is_text) = (entry_width(of), of.stored() == ColumnType::Text);
    let mut builder = Builder::new();
    let f = &mut builder;
    let state = f.parameter::<P>();
    let load_p = |f: &mut Builder, offset: usize| {
        let pointer = f.ldr_p(state, offset);
        f.variable(pointer)
    };
    let load_x = |f: &mut Builder, offset: usize| {
        let number = f.ldr_x(state, offset);
        f.variable(number)
    };
    let (lists, counts) = (load_p(f, offset_of!(UnnestState, lists)), load_p(f, offset_of!(UnnestState, counts)));
    let (parents, values, present) = (load_p(f, offset_of!(UnnestState, parents)), load_p(f, offset_of!(UnnestState, values)), load_p(f, offset_of!(UnnestState, present)));
    let (rows, row, done, room) = (load_x(f, offset_of!(UnnestState, rows)), load_x(f, offset_of!(UnnestState, row)), load_x(f, offset_of!(UnnestState, done)), load_x(f, offset_of!(UnnestState, most)));
    let zero = f.mov_x_imm(0);
    let any = f.variable(zero);
    let ones = f.constant::<B16>([1; 16]);
    let ones = f.variable(ones);
    let (end, start) = (f.label(), f.place_here());
    f.branch_x(row, Cond::AboveEq, rows, end);

    let place = f.add_p_scaled(lists, row, 4);
    let (first, rest) = f.ldp_x(place, 0);
    let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: f.variable(place) };
    let list = ListVars::new(f, text);
    let flags = f.orr_x(any, list.has_nulls);
    f.set(any, flags);
    let total = if padded { let count = f.ldr_w_at(counts, row); f.variable(count) } else { list.count };
    // How many values come from here now, and how many of these the list has.
    let zero = f.constant::<X>(0);
    let left = f.sub_x(total, done);
    let count = f.select_x(left, Cond::Below, room, left, room.fixed());
    let own = f.sub_or_zero_x(list.count, done);
    let own = f.select_x(own, Cond::Below, count, own, count);
    let (count, own) = (f.variable(count), f.variable(own));
    if padded {
        let is_missing = f.compare_x(own, Cond::Ne, count);
        let flags = f.orr_x(any, is_missing);
        f.set(any, flags);
    }

    let number = f.dup_4s(row);
    let number = f.variable(number);
    fill(f, parents, number.fixed().cast(), count, 4);
    let entries = list.entries(f);
    // Not after the end, where only the missing ones are left. A few bytes are read there in any case.
    let first = f.select_x(done, Cond::Below, list.count, done, list.count);
    let entry = add_entries(f, entries, first, width);
    let entry = f.variable(entry);
    if is_text {
        let first = list.first_byte(f);
        let before = f.sub_p_imm(entry, width);
        let before = f.ldr_w(before, 0);
        let before = f.select_x(done, Cond::Eq, zero, first, before);
        texts(f, list, entry, before, own, values);
    } else {
        copy_numbers(f, entry, own, values, width);
    }
    let known = f.label();
    fill(f, present, ones.fixed(), own, 16);
    if padded {
        // What's missing is null, and 0 as any other null.
        let none = f.constant::<B16>([0; 16]);
        let none = f.variable(none);
        let missing = f.sub_x(count, own);
        let (missing, all) = (f.variable(missing), f.label());
        f.branch_zero(missing, all);
        let to = f.add_p(present, own);
        let to = f.variable(to);
        fill(f, to, none.fixed(), missing, 16);
        let to = add_entries(f, values.fixed(), own.fixed(), of.stored().width());
        let to = f.variable(to);
        fill(f, to, none.fixed(), missing, 16 / of.stored().width());
        f.place(all);
    }
    f.branch_zero(list.has_nulls, known);
    let bits = { let entries = list.entries(f); add_entries(f, entries, list.count.fixed(), width) };
    let (bits, zero) = (f.variable(bits), f.mov_x_imm(0));
    let at = f.variable(zero);
    f.branch_zero(own, known);
    let next = f.place_here();
    let place = f.add_x(done, at);
    let is_there = bit(f, bits.fixed(), place);
    let to = f.add_p(present, at);
    f.strb(is_there, to, 0);
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::Below, own, next);
    f.place(known);

    for (pointer, width) in [(parents, 4), (values, of.stored().width()), (present, 1)] {
        let after = add_entries(f, pointer.fixed(), count.fixed(), width);
        f.set(pointer, after);
    }
    let fewer = f.sub_x(room, count);
    f.set(room, fewer);
    let more = f.add_x(done, count);
    f.set(done, more);
    f.branch_x(done, Cond::Ne, total, end);
    let zero = f.constant::<X>(0);
    f.set(done, zero);
    let after = f.add_x_imm(row, 1);
    f.set(row, after);
    f.branch_not_zero(room, start);

    f.place(end);
    f.str_x(row, state, offset_of!(UnnestState, row));
    f.str_x(done, state, offset_of!(UnnestState, done));
    f.str_x(any, state, offset_of!(UnnestState, has_nulls));
    let most = f.ldr_x(state, offset_of!(UnnestState, most));
    let written = f.sub_x(most, room);
    f.ret(written);
    builder.finish()
}

/// Writes the same vector until there are this many values, of which it has several. Most lists are short, so the first one is written in any case. This starts
/// new blocks.
fn fill(f: &mut Builder, to: Var<P>, vector: Val<B16>, count: Var<X>, in_vector: usize) {
    let (vector, at, left, done) = (f.variable(vector), f.get(to), f.get(count), f.label());
    let (at, left) = (f.variable(at), f.variable(left));
    let next = f.place_here();
    f.str_q(vector.fixed(), at, 0);
    f.branch_x_imm(left, Cond::BelowEq, in_vector, done);
    let after = f.add_p_imm(at, 16);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, in_vector);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
}

/// The same for the values of a list, which can be anywhere.
fn copy_numbers(f: &mut Builder, from: Var<P>, count: Var<X>, to: Var<P>, width: usize) {
    let (from, at, left, done) = (f.get(from), f.get(to), f.get(count), f.label());
    let (from, at, left) = (f.variable(from), f.variable(at), f.variable(left));
    let next = f.place_here();
    let vector = f.ldr_q(from, 0);
    f.str_q(vector, at, 0);
    f.branch_x_imm(left, Cond::BelowEq, 16 / width, done);
    for pointer in [from, at] {
        let after = f.add_p_imm(pointer, 16);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 16 / width);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
}

/// Writes the two numbers of each text. They stay where they are.
fn texts(f: &mut Builder, list: ListVars, entry: Var<P>, before: Val<X>, count: Var<X>, to: Var<P>) {
    let (before, at, left, done) = (f.variable(before), f.get(to), f.get(count), f.label());
    let (at, left) = (f.variable(at), f.variable(left));
    let next = f.place_here();
    f.branch_zero(left, done);
    let end = f.ldr_w(entry, 0);
    let (len, address) = (f.sub_x(end, before), f.add_p(list.start, before));
    f.set(before, end);
    let [first, rest] = text_at(f, len, address);
    f.stp_x(first, rest, at, 0);
    for (pointer, by) in [(entry, 4), (at, 16)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
}

/// The same for series, where each row has three numbers with 64 bits.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SeriesState {
    /// The first values.
    pub firsts: *const i64,
    /// The steps, or if they have months, a value that the last one isn't after.
    pub others: *const i64,
    /// How many values there are. If the steps have months, only whether there are any.
    pub counts: *const i64,
    pub rows: usize,
    /// The next row, and how many of its values were there already.
    pub row: usize,
    pub done: usize,
    /// If the steps have months, the next value. Only if some were there already.
    pub value: i64,
    pub most: usize,
    /// See [`UnnestState`]. The bytes that say what isn't null are only written if the kernel is `padded`. Then, a row without values comes once.
    pub parents: *mut u32,
    pub values: *mut u8,
    pub present: *mut u8,
    pub has_nulls: u64,
}

/// See [`UnnestFn`].
pub type SeriesFn = unsafe extern "C" fn(*mut SeriesState) -> usize;

/// From one value to the next one: some months, and then something that's always the same, in the units of the type. Both go in the same direction, and at least one of them isn't 0.
///
/// With a time zone, the values are moments in UTC, but the months are added to the local time, and then the rest, which are days. If there's no such time on a day, it goes on from
/// the later one. After that, `hours` are added to the moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonthStep {
    pub months: i32,
    pub more: i64,
    pub zone: Option<Zone>,
    pub hours: i64,
}

impl MonthStep {
    /// The next value. A simple version, which returns `None` if it doesn't fit.
    pub fn after(self, value: i64, ty: Type) -> Option<i64> {
        let day = length_of_day(ty).expect("it's about days");
        let months_later = |time: i64| DateFunction::AddMonths(self.months).apply(time.div_euclid(day)).checked_mul(day)?.checked_add(time.rem_euclid(day));
        let Some(zone) = self.zone else { return months_later(value)?.checked_add(self.more) };
        let offset = |time: i64, is_local: bool| zone.offset(time.div_euclid(day / DAY), is_local) * (day / DAY);
        let by_local_time = |value: i64, later: &dyn Fn(i64) -> Option<i64>| {
            let time = later(value.checked_add(offset(value, false))?)?;
            time.checked_sub(offset(time, true))
        };
        let value = if self.months == 0 { value } else { by_local_time(value, &months_later)? };
        let value = if self.more == 0 { value } else { by_local_time(value, &|time| time.checked_add(self.more))? };
        value.checked_add(self.hours)
    }

    pub fn goes_up(self) -> bool {
        self.months > 0 || self.more > 0 || self.hours > 0
    }

    /// At least this much is between two values. No two offsets of a zone are further apart than a day.
    pub fn shortest(self, ty: Type) -> i128 {
        let day = length_of_day(ty).expect("it's about days") as i128;
        let months = 28 * day * self.months.unsigned_abs() as i128 + self.more.unsigned_abs() as i128;
        let time = if self.zone.is_some() { (months - day).max(months / 4) } else { months };
        (time + self.hours.unsigned_abs() as i128).max(1)
    }
}

/// The variables of the kernels for series.
struct Series {
    state: Var<P>,
    firsts: Var<P>,
    others: Var<P>,
    counts: Var<P>,
    parents: Var<P>,
    values: Var<P>,
    present: Var<P>,
    rows: Var<X>,
    row: Var<X>,
    done: Var<X>,
    room: Var<X>,
    has_nulls: Var<X>,
}

impl Series {
    fn new(f: &mut Builder) -> Series {
        let state = f.parameter::<P>();
        let mut pointer = |offset: usize| {
            let pointer = f.ldr_p(state, offset);
            f.variable(pointer)
        };
        let (firsts, others, counts) = (pointer(offset_of!(SeriesState, firsts)), pointer(offset_of!(SeriesState, others)), pointer(offset_of!(SeriesState, counts)));
        let (parents, values, present) = (pointer(offset_of!(SeriesState, parents)), pointer(offset_of!(SeriesState, values)), pointer(offset_of!(SeriesState, present)));
        let mut number = |offset: usize| {
            let number = f.ldr_x(state, offset);
            f.variable(number)
        };
        let (rows, row, done, room) = (number(offset_of!(SeriesState, rows)), number(offset_of!(SeriesState, row)), number(offset_of!(SeriesState, done)), number(offset_of!(SeriesState, most)));
        let zero = f.mov_x_imm(0);
        let has_nulls = f.variable(zero);
        Series { state, firsts, others, counts, parents, values, present, rows, row, done, room, has_nulls }
    }

    /// Whether the row has a value, for this many places in a row. The result is 1 or 0.
    fn mark(&self, f: &mut Builder, count: Var<X>) -> Val<X> {
        let own = f.ldr_x_at(self.counts, self.row);
        let is_there = f.compare_x_imm(own, Cond::Ne, 0);
        let is_missing = f.compare_x_imm(own, Cond::Eq, 0);
        let flags = f.orr_x(self.has_nulls, is_missing);
        f.set(self.has_nulls, flags);
        let (vector, is_there) = (f.dup_16b(is_there), f.variable(is_there));
        fill(f, self.present, vector, count, 16);
        is_there.fixed()
    }

    fn move_on(&self, f: &mut Builder, count: Val<X>) {
        for (pointer, width) in [(self.parents, 4), (self.values, 8), (self.present, 1)] {
            let after = add_entries(f, pointer.fixed(), count, width);
            f.set(pointer, after);
        }
        let fewer = f.sub_x(self.room, count);
        f.set(self.room, fewer);
        let more = f.add_x(self.done, count);
        f.set(self.done, more);
    }

    fn next_row(&self, f: &mut Builder) {
        let zero = f.constant::<X>(0);
        f.set(self.done, zero);
        let after = f.add_x_imm(self.row, 1);
        f.set(self.row, after);
    }

    fn finish(self, mut f: Builder) -> Function {
        f.str_x(self.row, self.state, offset_of!(SeriesState, row));
        f.str_x(self.done, self.state, offset_of!(SeriesState, done));
        f.str_x(self.has_nulls, self.state, offset_of!(SeriesState, has_nulls));
        let most = f.ldr_x(self.state, offset_of!(SeriesState, most));
        let written = f.sub_x(most, self.room);
        f.ret(written);
        f.finish()
    }
}

/// The kernel for series. Their values always have 64 bits.
pub fn series(padded: bool) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let vars = Series::new(f);
    let (end, start) = (f.label(), f.place_here());
    f.branch_x(vars.row, Cond::AboveEq, vars.rows, end);
    let own = f.ldr_x_at(vars.counts, vars.row);
    let (zero, one) = (f.constant::<X>(0), f.constant::<X>(1));
    let total = if padded { f.select_x(own, Cond::Eq, zero, one, own) } else { own };
    let total = f.variable(total);
    let left = f.sub_x(total, vars.done);
    let count = f.select_x(left, Cond::Below, vars.room, left, vars.room.fixed());
    let count = f.variable(count);
    let number = f.dup_4s(vars.row);
    fill(f, vars.parents, number.cast(), count, 4);
    let (first, step) = (f.ldr_x_at(vars.firsts, vars.row), f.ldr_x_at(vars.others, vars.row));
    let distance = f.mul_x(step, vars.done);
    let first = f.add_x(first, distance);
    if padded {
        // Where there's no value, it's 0, as any other null.
        let (first, step) = (f.variable(first), f.variable(step));
        let is_there = vars.mark(f, count);
        let zero = f.constant::<X>(0);
        let is_there = f.sub_x(zero, is_there);
        let first = f.and_x(first, is_there);
        let to = f.get(vars.values);
        write_series(f, to, first, step.fixed(), count.fixed());
    } else {
        let to = f.get(vars.values);
        write_series(f, to, first, step, count.fixed());
    }
    vars.move_on(f, count.fixed());
    f.branch_x(vars.done, Cond::Ne, total, end);
    vars.next_row(f);
    f.branch_not_zero(vars.room, start);
    f.place(end);
    vars.finish(builder)
}

/// The same if there are months in the step, or days with a time zone. Each value depends on the one before. Without a zone, that's only until its day is one that every month has.
pub fn months(of: Type, step: MonthStep, padded: bool) -> Function {
    let day = length_of_day(of).expect("it's about days");
    let days = Bounds::new(i64::MIN / day - 1, i64::MAX / day);
    let mut builder = Builder::new();
    let f = &mut builder;
    let vars = Series::new(f);
    let value = f.ldr_x(vars.state, offset_of!(SeriesState, value));
    let value = f.variable(value);
    let (end, row_done, start) = (f.label(), f.label(), f.place_here());
    f.branch_x(vars.row, Cond::AboveEq, vars.rows, end);
    let (first, last, own) = (f.ldr_x_at(vars.firsts, vars.row), f.ldr_x_at(vars.others, vars.row), f.ldr_x_at(vars.counts, vars.row));
    let (last, own, zero) = (f.variable(last), f.variable(own), f.constant::<X>(0));
    let next = f.select_x(vars.done, Cond::Eq, zero, first, value.fixed());
    f.set(value, next);
    if padded {
        let any = f.label();
        f.branch_not_zero(own, any);
        let zero = f.constant::<X>(0);
        f.str_w(vars.row, vars.parents, 0);
        f.str_x(zero, vars.values, 0);
        f.strb(zero, vars.present, 0);
        let one = f.constant::<X>(1);
        f.set(vars.has_nulls, one);
        vars.move_on(f, one);
        f.jump(row_done);
        f.place(any);
    } else {
        f.branch_zero(own, row_done);
    }

    let (each, store) = (f.place_here(), f.label());
    let date_and_time = |f: &mut Builder, value: Val<X>| {
        let (date, unit) = (rounded_down(f, Arithmetic::Floor, value, day), f.constant::<X>(day as u64));
        (date, f.msub_x(date, unit, value))
    };
    let (date, time) = date_and_time(f, value.fixed());
    let (date, time) = (f.variable(date), f.variable(time));
    if step.more == 0 && step.zone.is_none() {
        // Every month has this day. So the values only differ in their month, and there can be several at once.
        let single = f.label();
        let day_of_month = of_date(f, DateFunction::Day, date.fixed(), days);
        let day_of_month = f.variable(day_of_month);
        f.branch_x_imm(day_of_month, Cond::Above, 28, single);
        let (first, before) = (of_date(f, DateFunction::Months, date.fixed(), days), f.sub_x_imm(day_of_month, 1));
        let last_date = rounded_down(f, Arithmetic::Floor, last.fixed(), day);
        let unit = f.constant::<X>(day as u64);
        let last_time = f.msub_x(last_date, unit, last);
        // The month of the last value is the one of the limit, or if that's too late in there, the one before.
        let limit = of_date(f, DateFunction::Months, last_date, days);
        let start = of_date(f, DateFunction::FromMonths, limit, days);
        let same_day = f.add_x(start, before);
        let (days_after, time_after) = (f.sub_x(same_day, last_date), f.sub_x(time, last_time));
        let after = f.madd_x(days_after, unit, time_after);
        let zero = f.constant::<X>(0);
        let (is_past, months) = if step.months > 0 {
            (f.compare_x(after, Cond::Gt, zero), f.sub_x(limit, first))
        } else {
            (f.compare_x(after, Cond::Lt, zero), f.sub_x(first, limit))
        };
        let distance = f.sub_x(months, is_past);
        let months = step.months.unsigned_abs() as u64;
        let steps = if months.is_power_of_two() { f.lsr_x(distance, months.ilog2() as usize) } else { divide(f, distance, months) };
        let all = f.add_x_imm(steps, 1);
        let count = f.select_x(all, Cond::Below, vars.room, all, vars.room.fixed());
        let (first, before, all, count) = (f.variable(first), f.variable(before), f.variable(all), f.variable(count));
        let number = f.dup_4s(vars.row);
        fill(f, vars.parents, number.cast(), count, 4);
        if padded {
            let ones = f.constant::<B16>([1; 16]);
            fill(f, vars.present, ones, count, 16);
        }
        write_months(f, vars.values, [first, before, time, count], step.months, day);
        vars.move_on(f, count.fixed());
        f.branch_x(count, Cond::Eq, all, row_done);
        let steps = f.constant::<X>(step.months as i64 as u64);
        let next = f.madd_x(count, steps, first);
        let start = of_date(f, DateFunction::FromMonths, next, days);
        let (date, unit) = (f.add_x(start, before), f.constant::<X>(day as u64));
        let next = f.madd_x(date, unit, time);
        f.set(value, next);
        f.jump(store);
        f.place(single);
    }

    let one = f.constant::<X>(1);
    f.str_w(vars.row, vars.parents, 0);
    f.str_x(value, vars.values, 0);
    if padded {
        f.strb(one, vars.present, 0);
    }
    vars.move_on(f, one);
    let months_later = |f: &mut Builder, date: Val<X>, time: Val<X>| {
        let (later, unit) = (of_date(f, DateFunction::AddMonths(step.months), date, days), f.constant::<X>(day as u64));
        f.madd_x(later, unit, time)
    };
    let next = match step.zone {
        None => {
            let (next, more) = (months_later(f, date.fixed(), time.fixed()), f.constant::<X>(step.more as u64));
            f.add_x(next, more)
        }
        Some(zone) => {
            let mut next = value.fixed();
            for (_, is_months) in [(step.months != 0, true), (step.more != 0, false)].into_iter().filter(|(is_needed, _)| *is_needed) {
                let offset = offset_in(f, next, zone, false, day / DAY);
                let local = f.add_x(next, offset);
                let later = if is_months {
                    let (date, time) = date_and_time(f, local);
                    months_later(f, date, time)
                } else {
                    let more = f.constant::<X>(step.more as u64);
                    f.add_x(local, more)
                };
                let offset = offset_in(f, later, zone, true, day / DAY);
                next = f.sub_x(later, offset);
            }
            let hours = f.constant::<X>(step.hours as u64);
            f.add_x(next, hours)
        }
    };
    let next = f.variable(next);
    let (past, wrong) = if step.goes_up() { (Cond::Gt, Cond::Le) } else { (Cond::Lt, Cond::Ge) };
    f.branch_x(next, past, last, row_done);
    // It didn't fit.
    f.branch_x(next, wrong, value, row_done);
    let next = f.get(next);
    f.set(value, next);
    f.branch_not_zero(vars.room, each);
    f.place(store);
    f.str_x(value, vars.state, offset_of!(SeriesState, value));
    f.jump(end);

    f.place(row_done);
    vars.next_row(f);
    f.branch_not_zero(vars.room, start);
    f.place(end);
    vars.finish(builder)
}

/// How far local time is ahead of UTC, in the units of a timestamp, of which there are this many in a microsecond.
fn offset_in(f: &mut Builder, time: Val<X>, zone: Zone, is_local: bool, units: i64) -> Val<X> {
    if units == 1 {
        return offset(f, time, zone, is_local);
    }
    let micros = rounded_down(f, Arithmetic::Floor, time, units);
    let (offset, units) = (offset(f, micros, zone, is_local), f.constant::<X>(units as u64));
    f.mul_x(offset, units)
}

/// Writes timestamps that all have the same day of the month, given the number of the first month, how many days come before that day in each month, the time of day, and how
/// many there are. Four at once, and at least four. This starts new blocks.
fn write_months(f: &mut Builder, to: Var<P>, [first, before, time, count]: [Var<X>; 4], step: i32, day: i64) {
    let distances = f.constant::<S4>([0, 1, 2, 3].map(|place: i32| place.wrapping_mul(step) as u32));
    let months = f.dup_4s(first);
    let months = f.add_4s(months, distances);
    let by = f.constant::<S4>([4i32.wrapping_mul(step) as u32; 4]);
    let (before, time) = (f.dup_4s(before), f.dup_2d(time));
    let (months, by, before, time) = (f.variable(months), f.variable(by), f.variable(before), f.variable(time));
    let (at, left, done) = (f.get(to), f.get(count), f.label());
    let (at, left) = (f.variable(at), f.variable(left));
    // There's no multiplication of 64 bits, but without the zeros at its end, a day fits in 32.
    let zeros = day.trailing_zeros() as usize;
    let next = f.place_here();
    let days = start_of_any_month(f, months.fixed());
    let (days, unit) = (f.add_4s(days, before), f.constant::<S4>([(day >> zeros) as u32; 4]));
    for (half, days) in [f.smull_2d(days, unit), f.smull2_2d(days, unit)].into_iter().enumerate() {
        let zeros = f.constant::<D2>([zeros as u64; 2]);
        let midnight = f.ushl_2d(days, zeros);
        let values = f.add_2d(midnight, time);
        f.str_q(values, at, half * 16);
    }
    f.branch_x_imm(left, Cond::BelowEq, 4, done);
    let after = f.add_p_imm(at, 32);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 4);
    f.set(left, fewer);
    let more = f.add_4s(months, by);
    f.set(months, more);
    f.jump(next);
    f.place(done);
}
