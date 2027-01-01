//! Kernels that find lines and columns in a CSV file by their [marks](super::marks), without looking at the file itself.

use super::marks_from;
use backend::{BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::{mem::offset_of, ops::Range};

/// Where to look for lines, and where to write what's found.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LineSearch {
    /// The file, or a part of it. All places are distances from here.
    pub bytes: *const u8,
    /// The number after those of the last bytes must not be 0.
    pub breaks: *const u64,
    /// Where the first line starts, and the end of the last one. There has to be at least one byte. Afterwards, `from` is where the
    /// next line starts.
    pub from: u64,
    pub to: u64,
    /// For each line, where it starts, and its line break. They need room for all lines that are wanted.
    pub starts: *mut u32,
    pub ends: *mut u32,
}

/// Finds this many lines (at least one), or fewer if there are no more. Returns how many it has found.
pub type LinesFn = unsafe extern "C" fn(*mut LineSearch, usize) -> u64;

/// If empty lines don't count, neither do those with only a carriage return.
pub fn lines(with_empty: bool) -> Function {
    let mut f = Builder::new();
    let (search, most) = (f.parameter::<P>(), f.parameter::<X>());
    let [bytes, breaks, starts, ends] =
        [offset_of!(LineSearch, bytes), offset_of!(LineSearch, breaks), offset_of!(LineSearch, starts), offset_of!(LineSearch, ends)].map(|offset| {
            let pointer = f.ldr_p(search, offset);
            f.variable(pointer)
        });
    let [start, to] = [offset_of!(LineSearch, from), offset_of!(LineSearch, to)].map(|offset| {
        let place = f.ldr_x(search, offset);
        f.variable(place)
    });
    let zero = f.mov_x_imm(0);
    let count = f.variable(zero);
    // The marks of the current 64 bytes that are left, and where these start.
    let number = f.lsr_x(start, 6);
    let from = f.add_p_scaled(breaks, number, 3);
    let marks = f.ldr_x(from, 0);
    let from = f.variable(from);
    let ones = f.constant::<X>(u64::MAX);
    let later = f.lsl_x_by(ones, start);
    let marks = f.and_x(marks, later);
    let marks = f.variable(marks);
    let base = f.lsl_x(number, 6);
    let base = f.variable(base);
    let line = f.uninitialized::<X>();
    let (more, check, short, counted, done) = (f.label(), f.label(), f.label(), f.label(), f.label());
    f.branch_zero(marks, more);

    let next = f.place_here();
    let end = f.trailing_zeros_x(marks);
    let end = f.add_x(base, end);
    let others = f.sub_x_imm(marks, 1);
    let others = f.and_x(marks, others);
    f.set(marks, others);
    f.str_w_at(start, starts, count);
    f.str_w_at(end, ends, count);
    f.set(line, start.fixed());
    let after = f.add_x_imm(end, 1);
    f.set(start, after);
    if !with_empty {
        let len = f.sub_x(end, line);
        f.branch_x_imm(len, Cond::BelowEq, 1, short);
    }
    f.place(counted);
    let after = f.add_x_imm(count, 1);
    f.set(count, after);
    f.branch_x(count, Cond::Eq, most, done);
    // Whether there's another line in the same bytes and how many bytes there are without one are two separate things for the CPU
    // to guess.
    f.place(check);
    f.branch_not_zero(marks, next);

    f.place(more);
    let after = f.add_p_imm(from, 8);
    f.set(from, after);
    let loaded = f.ldr_x(after, 0);
    f.set(marks, loaded);
    f.branch_zero(loaded, more);
    let distance = f.distance(from, breaks);
    let place = f.lsl_x(distance, 3);
    f.set(base, place);
    f.branch_x(base, Cond::Below, to, next);

    f.place(done);
    f.str_x(start, search, offset_of!(LineSearch, from));
    f.ret(count.fixed());

    // This line has at most one byte before its line break. If that's nothing, the first byte is the line break.
    f.place(short);
    let first = f.ldrb_at(bytes, line);
    f.branch_x_imm(first, Cond::Eq, b'\r' as usize, check);
    f.branch_x_imm(first, Cond::Eq, b'\n' as usize, check);
    f.jump(counted);
    f.finish()
}

/// Finds the same columns in many lines.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ColumnFinder {
    /// Their numbers, from left to right. There can be up to [`MOST_COLUMNS`].
    pub columns: Vec<usize>,
    /// Whether to look at all lines, or only at those in [`ColumnSearch::rows`].
    pub some: bool,
}

/// Each kernel starts at the beginning of the line, so more columns would be slightly faster. But compiling takes four times as long
/// for twice as many of them.
pub const MOST_COLUMNS: usize = 64;

/// Some lines, and where to write the places of their columns.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ColumnSearch {
    /// One number after the one with the end of the last line has to be readable.
    pub separators: *const u64,
    /// See [`LineSearch`].
    pub starts: *const u32,
    pub ends: *const u32,
    /// The numbers of the lines, if these aren't all.
    pub rows: *const u32,
    /// For each column, where its places go. They have the same numbers as the lines. If a line doesn't have a column, its place is
    /// the line break.
    pub places: *const *mut u32,
}

/// Takes how many lines there are, which is at least one. Always returns 0.
pub type ColumnsFn = unsafe extern "C" fn(*const ColumnSearch, usize) -> u64;

/// To get to a column that's at most this many separators away, their bits are removed one after the other. Otherwise they are
/// counted, which takes about as long for 5 to 12 of them.
const NEAR: usize = 8;

/// Where the first, second, and so on, bit of each byte is.
static BIT_PLACES: [[u8; 256]; 8] = {
    let mut table = [[0; 256]; 8];
    let mut byte = 0;
    while byte < 256 {
        let (mut bit, mut count) = (0, 0);
        while bit < 8 {
            if byte >> bit & 1 == 1 {
                table[count][byte] = bit;
                count += 1;
            }
            bit += 1;
        }
        byte += 1;
    }
    table
};

impl ColumnFinder {
    pub fn generate(&self) -> Function {
        let mut f = Builder::new();
        let (search, count) = (f.parameter::<P>(), f.parameter::<X>());
        let [separators, starts, ends, rows, places] = [
            offset_of!(ColumnSearch, separators),
            offset_of!(ColumnSearch, starts),
            offset_of!(ColumnSearch, ends),
            offset_of!(ColumnSearch, rows),
            offset_of!(ColumnSearch, places),
        ]
        .map(|offset| {
            let pointer = f.ldr_p(search, offset);
            f.variable(pointer)
        });
        let zero = f.mov_x_imm(0);
        let number = f.variable(zero);
        let next = f.place_here();
        let row = if self.some { f.ldr_w_at(rows, number) } else { f.get(number) };
        let (start, end) = (f.ldr_w_at(starts, row), f.ldr_w_at(ends, row));
        let (marks, left, sums, next_marks) = (f.uninitialized(), f.uninitialized(), f.uninitialized(), f.uninitialized());
        let mut line = Line { separators, places, row: f.variable(row), end: f.variable(end), base: f.variable(start), marks, left, sums, next: next_marks, f };
        if self.columns[0] == 0 {
            line.write(0, start);
        }
        line.load();
        let (mut before, mut far) = (0, vec![]);
        for (i, &column) in self.columns.iter().enumerate().filter(|(_, column)| **column > 0) {
            let distance = column - before;
            if distance <= NEAR {
                let counted = line.near(i, distance);
                far.push((i, distance, counted));
            } else {
                let found = line.f.label();
                line.count(i, distance, found);
                line.f.place(found);
            }
            before = column;
        }
        let f = &mut line.f;
        let after = f.add_x_imm(number, 1);
        f.set(number, after);
        f.branch_x(number, Cond::Ne, count, next);
        let zero = f.mov_x_imm(0);
        f.ret(zero);
        for (i, distance, Near { missed, found }) in far {
            line.f.place(missed);
            line.count(i, distance, found);
            line.f.jump(found);
        }
        line.f.finish()
    }

    /// The memory that the kernels read apart from what they get as arguments.
    pub fn memory() -> Range<usize> {
        let range = BIT_PLACES.as_ptr_range();
        range.start as usize..range.end as usize
    }
}

/// The search in a line.
struct Line {
    f: Builder,
    separators: Var<P>,
    places: Var<P>,
    row: Var<X>,
    end: Var<X>,
    /// 64 bytes of the file, and the marks in there that are after the last column.
    base: Var<X>,
    marks: Var<X>,
    /// While counting: how many separators are still needed, and for each byte of the marks, how many there are up to the end of it.
    left: Var<X>,
    sums: Var<X>,
    /// While skipping bytes without separators.
    next: Var<P>,
}

/// The blocks for a column that's usually near.
struct Near {
    /// Where to go if it's further away.
    missed: Label,
    /// Where to come back to.
    found: Label,
}

impl Line {
    /// Loads the marks of the 64 bytes from `base` on.
    fn load(&mut self) {
        let marks = marks_from(&mut self.f, self.separators, self.base);
        self.f.set(self.marks, marks);
    }

    /// Finds the separator before the next column.
    fn near(&mut self, column: usize, distance: usize) -> Near {
        let f = &mut self.f;
        let (missed, found) = (f.label(), f.label());
        let ones = f.constant::<X>(u64::MAX);
        let mut marks = self.marks.fixed();
        for _ in 1..distance {
            let less = f.add_x(marks, ones);
            marks = f.and_x(marks, less);
        }
        // If they aren't all in these bytes, the ones that are still have to be counted.
        f.branch_zero(marks, missed);
        let place = f.trailing_zeros_x(marks);
        let less = f.add_x(marks, ones);
        let left = f.and_x(marks, less);
        f.set(self.marks, left);
        self.write_after(column, place);
        self.f.place(found);
        Near { missed, found }
    }

    /// The same for any distance.
    fn count(&mut self, column: usize, distance: usize, found: Label) {
        let f = &mut self.f;
        // A constant for each column would be too many of them.
        let distance = if distance < 1 << 16 { f.mov_x_imm(distance) } else { f.constant::<X>(distance as u64) };
        let (left, sums) = (self.left, self.sums);
        f.set(left, distance);
        let (further, again, missing) = (f.label(), f.label(), f.label());
        f.place(again);
        let marks = f.fmov_d_x(self.marks);
        let counts = f.cnt_8b(marks);
        let counts = f.fmov_x_d(counts);
        let each = f.constant::<X>(0x0101_0101_0101_0101);
        let all_sums = f.mul_x(counts, each);
        f.set(sums, all_sums);
        let all = f.lsr_x(sums, 56);
        f.branch_x(all, Cond::Below, left, further);

        // The highest bit of each byte says whether that's enough. None of these additions reaches the next byte, because there are
        // at most 64.
        let high = f.constant::<X>(0x8080_8080_8080_8080);
        let wanted = f.mul_x(left, each);
        let least = f.sub_x(high, wanted);
        let enough = f.add_x(sums, least);
        let enough = f.and_x(enough, high);
        let bit = f.trailing_zeros_x(enough);
        let byte_start = f.sub_x_imm(bit, 7);
        // How many bits are still needed in the first byte that has enough, and which ones it has.
        let earlier = f.lsl_x(sums, 8);
        let earlier = f.lsr_x_by(earlier, byte_start);
        let byte_mask = Mask(BitRange { start: 0, len: 8 });
        let earlier = f.and_x_imm(earlier, byte_mask);
        let needed = f.sub_x(left, earlier);
        let needed = f.sub_x_imm(needed, 1);
        let byte = f.lsr_x_by(self.marks, byte_start);
        let byte = f.and_x_imm(byte, byte_mask);
        let table = f.constant::<P>(BIT_PLACES.as_ptr() as u64);
        let entry = f.add_x_lsl(byte, needed, 8);
        let place = f.ldrb_at(table, entry);
        let place = f.add_x(place, byte_start);
        let later = f.constant::<X>(u64::MAX - 1);
        let later = f.lsl_x_by(later, place);
        let marks = f.and_x(self.marks, later);
        f.set(self.marks, marks);
        self.write_after(column, place);
        self.f.jump(found);

        let f = &mut self.f;
        f.place(further);
        let all = f.lsr_x(sums, 56);
        let less = f.sub_x(left, all);
        f.set(left, less);
        let base = f.add_x_imm(self.base, 64);
        f.set(self.base, base);
        f.branch_x(base, Cond::Above, self.end, missing);
        self.load();
        // Without any separator, this goes on with whole numbers until there is one. The end of the line is one as well.
        let f = &mut self.f;
        f.branch_not_zero(self.marks, again);
        let number = f.lsr_x(self.base, 6);
        let next = f.add_p_scaled(self.separators, number, 3);
        f.set(self.next, next);
        let skip = f.place_here();
        let next = f.add_p_imm(self.next, 8);
        f.set(self.next, next);
        let marks = f.ldr_x(next, 0);
        f.set(self.marks, marks);
        f.branch_zero(marks, skip);
        let distance = f.distance(self.next, self.separators);
        let base = f.lsl_x(distance, 3);
        f.set(self.base, base);
        f.jump(again);

        // The same happens for all columns after this one.
        let f = &mut self.f;
        f.place(missing);
        let none = f.mov_x_imm(0);
        f.set(self.marks, none);
        let end = f.get(self.end);
        self.write(column, end);
        self.f.jump(found);
    }

    /// The column starts after this separator. If that isn't in this line anymore, the line doesn't have the column.
    fn write_after(&mut self, column: usize, separator: Val<X>) {
        let f = &mut self.f;
        let place = f.add_x(self.base, separator);
        let place = f.add_x_imm(place, 1);
        let place = f.select_x(place, Cond::Below, self.end, place, self.end);
        self.write(column, place);
    }

    fn write(&mut self, column: usize, place: Val<X>) {
        let f = &mut self.f;
        let to = f.ldr_p(self.places, column * size_of::<*mut u32>());
        f.str_w_at(place, to, self.row);
    }
}
