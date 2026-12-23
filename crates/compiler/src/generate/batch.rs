//! Loops over a batch.
//!
//! Each step handles 8 rows, in two groups of 4. A mask with one 32-bit lane per row says which
//! rows are active. What a value looks like in registers is only decided here, while generating.

use super::{GroupState, Parameters, ROWS_PER_STEP, column_pointers, pack};
use crate::{ColumnType, Comparison, Pipeline, Step, Value, hash};
use backend::{BitRange, Builder, Cond, D2, P, S4, Val, Var, X};
use std::{array::from_fn, collections::{BTreeMap, HashMap}, mem::offset_of};

const GROUPS: usize = 2;

/// Four rows of a value.
#[derive(Clone, Copy)]
pub enum Lanes {
    Narrow(Val<S4>),
    Wide([Val<D2>; 2]),
    /// All bits of a lane are set for true, and none for false.
    Mask(Val<S4>),
}

/// Four rows of a value that may be null.
#[derive(Clone, Copy)]
pub struct Group {
    pub lanes: Lanes,
    /// Where it isn't null, or `None` if it never is.
    pub valid: Option<Val<S4>>,
}

/// Rows that are active, or `None` for all.
type Active = Option<Val<S4>>;

struct Column {
    values: Var<P>,
    valid: Option<Var<P>>,
    ty: ColumnType,
}

/// A running sum, and the slots that it's added to at the end. There can be one per group, so that
/// they don't have to wait for each other.
enum Total {
    /// The number of rows, in 32-bit lanes.
    Count { sums: Vec<Var<S4>>, slots: Vec<usize> },
    Sum { sums: Vec<Var<D2>>, slot: usize },
}

/// Where the active rows are appended to.
struct Buffer {
    hashes: Option<Var<P>>,
    /// Unless there is no filter. Then all rows are active.
    rows: Option<BufferedRows>,
}

struct BufferedRows {
    out: Var<P>,
    /// How many bytes have been appended.
    end: Var<X>,
    /// The numbers of the current rows.
    current: [Var<S4>; GROUPS],
}

struct Generator<'a> {
    steps: &'a [Step],
    f: &'a mut Builder,
    /// The ones that this loop reads, by number.
    columns: BTreeMap<usize, Column>,
    totals: Vec<Total>,
    buffer: Option<Buffer>,
    /// The first word of the largest row that's good enough, in all lanes.
    bound: Option<Var<D2>>,
}

pub fn generate(f: &mut Builder, pipeline: &Pipeline, steps: &[Step], nulls: bool, parameters: Parameters) {
    let mut columns = BTreeMap::new();
    for step in steps {
        if let Step::Column { column: number, .. } = *step {
            let column = &pipeline.columns[number];
            let (values, valid) = column_pointers(f, parameters.input, number, column, nulls);
            columns.insert(number, Column { values, valid, ty: column.ty });
        }
    }
    let mut g = Generator { steps, f, columns, totals: vec![], buffer: None, bound: None };
    if steps.iter().any(|s| matches!(s, Step::Buffer { .. })) {
        g.start_buffer(parameters.state);
    } else {
        g.start_totals();
    }
    if steps.iter().any(|s| matches!(s, Step::KeepBest { .. })) {
        let bound = g.f.ldr_p(parameters.state, offset_of!(GroupState, bound));
        let bound = g.f.ldr_x(bound, 0);
        let bound = g.f.dup_2d(bound);
        g.bound = Some(g.f.variable(bound));
    }
    g.run(parameters.rows);
    g.add_totals(parameters.state);
    g.finish_buffer(parameters);
}

/// The memory that generated code reads apart from what it gets as arguments.
pub fn constants() -> std::ops::Range<usize> {
    let range = MOVE_TO_FRONT.as_ptr_range();
    range.start as usize..range.end as usize
}

/// For each combination of 4 active lanes, how to move them to the front.
static MOVE_TO_FRONT: [[u8; 16]; 16] = {
    let mut table = [[0; 16]; 16];
    let mut active = 0;
    while active < 16 {
        let (mut from, mut to) = (0, 0);
        while from < 16 {
            if active >> (from / 4) & 1 == 1 {
                table[active][to] = from as u8;
                to += 1;
            }
            from += 1;
        }
        active += 1;
    }
    table
};

impl Generator<'_> {
    fn start_buffer(&mut self, state: Var<P>) {
        let f = &mut *self.f;
        let pointer = |f: &mut Builder, field| {
            let pointer = f.ldr_p(state, field);
            f.variable(pointer)
        };
        let has_hashes = self.steps.iter().any(|s| matches!(s, Step::Buffer { hash: Some(_) }));
        let hashes = has_hashes.then(|| pointer(f, offset_of!(GroupState, hashes)));
        let filtered = self.steps.iter().any(|s| matches!(s, Step::Keep(_) | Step::KeepBest { .. }));
        let rows = filtered.then(|| {
            let out = pointer(f, offset_of!(GroupState, rows));
            let end = f.mov_x_imm(0);
            let end = f.variable(end);
            let current = from_fn(|group| {
                let first = f.constant(from_fn(|i| (group * 4 + i) as u32));
                f.variable(first)
            });
            BufferedRows { out, end, current }
        });
        self.buffer = Some(Buffer { hashes, rows });
    }

    fn finish_buffer(&mut self, parameters: Parameters) {
        let count = match self.buffer {
            Some(Buffer { rows: Some(BufferedRows { end, .. }), .. }) => self.f.lsr_x(end, 2),
            Some(_) => parameters.rows.fixed(),
            None => return,
        };
        self.f.str_x(count, parameters.state, offset_of!(GroupState, buffered));
    }

    fn start_totals(&mut self) {
        let sums = self.steps.iter().filter(|s| matches!(s, Step::Sum { .. })).count();
        // With little else to do, a single running sum would be what the loop waits for.
        let parts = if sums > 1 { 1 } else { GROUPS };
        let zero = self.f.constant::<D2>([0; 2]);
        let mut slots = vec![];
        for step in self.steps {
            if let Step::Sum { low, high, .. } = step {
                slots.push(*low);
                slots.extend(*high);
            }
        }
        for slot in slots {
            let sums = (0..parts).map(|_| self.f.variable(zero)).collect();
            self.totals.push(Total::Sum { sums, slot });
        }
        let mut counts: Vec<(Option<usize>, Vec<usize>)> = vec![];
        for step in self.steps {
            // Values that can't be null here are counted together with the rows.
            let (what, slot) = match *step {
                Step::CountRows { slot } => (None, slot),
                Step::CountValues { value, slot } => (self.nullable_column(value), slot),
                _ => continue,
            };
            match counts.iter_mut().find(|(w, _)| *w == what) {
                Some((_, slots)) => slots.push(slot),
                None => counts.push((what, vec![slot])),
            }
        }
        for (_, slots) in counts {
            let sums = (0..parts).map(|_| self.f.variable(zero.cast())).collect();
            self.totals.push(Total::Count { sums, slots });
        }
    }

    /// The column that a value is from, if it can be null in this version of the code.
    fn nullable_column(&self, value: Value) -> Option<usize> {
        let column = self.steps.iter().find_map(|s| match s {
            Step::Column { out, column } if *out == value => Some(*column),
            _ => None,
        });
        column.filter(|c| self.columns[c].valid.is_some())
    }

    /// Generates the loop over all rows.
    fn run(&mut self, rows: Var<X>) {
        let left = self.f.get(rows);
        let left = self.f.variable(left);
        let (rest, done) = (self.f.label(), self.f.label());
        self.f.branch_x_imm(left, Cond::Lt, ROWS_PER_STEP, rest);

        let start = self.f.place_here();
        self.step([None; GROUPS]);
        for &Column { values, valid, ty } in self.columns.values() {
            let next = self.f.add_p_imm(values, ROWS_PER_STEP * ty.width());
            self.f.set(values, next);
            if let Some(valid) = valid {
                let next = self.f.add_p_imm(valid, 1);
                self.f.set(valid, next);
            }
        }
        if let Some(Buffer { rows: Some(rows), .. }) = &self.buffer {
            for current in rows.current {
                let step = self.f.constant([ROWS_PER_STEP as u32; 4]);
                let next = self.f.add_4s(current, step);
                self.f.set(current, next);
            }
        }
        let next = self.f.sub_x_imm(left, ROWS_PER_STEP);
        self.f.set(left, next);
        self.f.branch_x_imm(left, Cond::Ge, ROWS_PER_STEP, start);

        // The last step ignores the rows after the end.
        self.f.place(rest);
        self.f.branch_zero(left, done);
        let left = self.f.get(left);
        let left = self.f.dup_4s(left);
        let active = from_fn(|group| {
            let rows = self.f.constant::<S4>(from_fn(|i| (group * 4 + i) as u32));
            Some(self.f.cmgt_4s(left, rows))
        });
        self.step(active);
        self.f.place(done);
    }

    /// Generates the steps of the loop once.
    fn step(&mut self, mut active: [Active; GROUPS]) {
        let mut values: HashMap<Value, [Group; GROUPS]> = HashMap::new();
        for step in self.steps {
            match *step {
                Step::Column { out, column } => {
                    values.insert(out, self.column(column));
                }
                Step::Constant { out, value, ty } => {
                    let lanes = match ty {
                        ColumnType::Int32 => Lanes::Narrow(self.f.constant([value as u32; 4])),
                        ColumnType::Int64 => Lanes::Wide([self.f.constant([value as u64; 2]); 2]),
                    };
                    values.insert(out, [Group { lanes, valid: None }; GROUPS]);
                }
                Step::Compare { out, op, left, right } => {
                    let (left, right) = (values[&left], values[&right]);
                    let groups = from_fn(|g| Group {
                        lanes: Lanes::Mask(self.compare(op, left[g].lanes, right[g].lanes)),
                        valid: self.both(left[g].valid, right[g].valid),
                    });
                    values.insert(out, groups);
                }
                Step::Keep(value) => {
                    for (g, group) in values[&value].into_iter().enumerate() {
                        let Lanes::Mask(mask) = group.lanes else { unreachable!("only comparisons are kept") };
                        let valid = self.both(Some(mask), group.valid);
                        active[g] = self.both(active[g], valid);
                    }
                }
                Step::CountRows { slot } => self.count(active, slot),
                Step::CountValues { value, slot } => {
                    let groups = values[&value];
                    let counted = from_fn(|g| self.both(active[g], groups[g].valid));
                    self.count(counted, slot);
                }
                Step::Sum { value, low, high } => {
                    for (g, group) in values[&value].into_iter().enumerate() {
                        let mask = self.both(active[g], group.valid);
                        self.sum(g, group.lanes, mask, low, high);
                    }
                }
                Step::Hash { out, ref of, mask } => {
                    let groups = from_fn(|g| {
                        let of: Vec<Group> = of.iter().map(|(value, _)| values[value][g]).collect();
                        Group { lanes: Lanes::Narrow(self.hash(&of, mask)), valid: None }
                    });
                    values.insert(out, groups);
                }
                Step::Buffer { hash } => {
                    let lanes = |group: Group| if let Lanes::Narrow(lanes) = group.lanes { lanes } else { unreachable!() };
                    self.append(hash.map(|hash| values[&hash].map(lanes)), active);
                }
                Step::FloatOrder { out, value } => {
                    let groups = values[&value].map(|group| pack::float_order_lanes(self.f, group));
                    values.insert(out, groups);
                }
                Step::Pack { out, word, ref of } => {
                    let groups = from_fn(|g| {
                        let of: Vec<_> = of.iter().map(|(value, piece)| (values[value][g], *piece)).collect();
                        Group { lanes: pack::pack_lanes(self.f, word, &of), valid: None }
                    });
                    values.insert(out, groups);
                }
                Step::KeepBest { ref words } => {
                    for (g, word) in values[&words[0]].into_iter().enumerate() {
                        let within = pack::lanes_within(self.f, word.lanes, self.bound.unwrap());
                        active[g] = self.both(active[g], Some(within));
                    }
                }
                _ => unreachable!("`{step}` is only for single rows"),
            }
        }
    }

    fn column(&mut self, column: usize) -> [Group; GROUPS] {
        let Column { values, valid, ty } = self.columns[&column];
        let f = &mut *self.f;
        let valid = valid.map(|valid| f.ld1r_16b(valid));
        let lanes = match ty {
            ColumnType::Int32 => {
                let (a, b) = f.ldp_q(values, 0);
                [Lanes::Narrow(a.cast()), Lanes::Narrow(b.cast())]
            }
            ColumnType::Int64 => from_fn(|g| {
                let (a, b) = f.ldp_q(values, g * 32);
                Lanes::Wide([a.cast(), b.cast()])
            }),
        };
        from_fn(|g| Group {
            lanes: lanes[g],
            valid: valid.map(|bits| {
                let rows = f.constant::<S4>(from_fn(|i| 1 << (g * 4 + i)));
                f.cmtst_4s(bits.cast(), rows)
            }),
        })
    }

    fn compare(&mut self, op: Comparison, left: Lanes, right: Lanes) -> Val<S4> {
        let f = &mut *self.f;
        let mask = match (left, right) {
            (Lanes::Narrow(l), Lanes::Narrow(r)) => match op {
                Comparison::Eq | Comparison::Ne => f.cmeq_4s(l, r),
                Comparison::Lt => f.cmgt_4s(r, l),
                Comparison::Le => f.cmge_4s(r, l),
                Comparison::Gt => f.cmgt_4s(l, r),
                Comparison::Ge => f.cmge_4s(l, r),
            },
            (Lanes::Wide(l), Lanes::Wide(r)) => {
                let [a, b] = from_fn(|i| match op {
                    Comparison::Eq | Comparison::Ne => f.cmeq_2d(l[i], r[i]),
                    Comparison::Lt => f.cmgt_2d(r[i], l[i]),
                    Comparison::Le => f.cmge_2d(r[i], l[i]),
                    Comparison::Gt => f.cmgt_2d(l[i], r[i]),
                    Comparison::Ge => f.cmge_2d(l[i], r[i]),
                });
                f.uzp1_4s(a.cast(), b.cast())
            }
            _ => unreachable!("both sides have the same type"),
        };
        if op == Comparison::Ne { f.not_q(mask).cast() } else { mask }
    }

    /// The same as [`hash::hash`].
    fn hash(&mut self, of: &[Group], mask: u32) -> Val<S4> {
        let mut words = vec![];
        for group in of {
            let lanes = match group.lanes {
                Lanes::Wide([a, b]) => vec![self.f.uzp1_4s(a.cast(), b.cast()), self.f.uzp2_4s(a.cast(), b.cast())],
                Lanes::Narrow(lanes) | Lanes::Mask(lanes) => vec![lanes],
            };
            words.extend(lanes.into_iter().map(|lanes| group.valid.map_or(lanes, |valid| self.f.and(lanes, valid))));
        }
        let f = &mut *self.f;
        let multiplier = f.constant::<S4>([hash::MULTIPLIER; 4]);
        let mut mixed: Option<Val<S4>> = None;
        for word in words {
            let input = mixed.map_or(word, |mixed| f.eor(mixed, word));
            let product = f.mul_4s(input, multiplier);
            let high = f.ushr_4s(product, hash::SHIFT);
            mixed = Some(f.eor(product, high));
        }
        let last = f.constant::<S4>([hash::LAST_MULTIPLIER; 4]);
        let hash = f.mul_4s(mixed.expect("there is at least one key"), last);
        if mask == u32::MAX {
            return hash;
        }
        let mask = f.constant::<S4>([mask; 4]);
        f.and(hash, mask)
    }

    fn append(&mut self, hashes: Option<[Val<S4>; GROUPS]>, active: [Active; GROUPS]) {
        let f = &mut *self.f;
        let buffer = self.buffer.as_ref().unwrap();
        let hashes = hashes.zip(buffer.hashes);
        let Some(rows) = &buffer.rows else {
            let (hashes, to) = hashes.expect("without a filter, there's nothing else to buffer");
            f.stp_q(hashes[0], hashes[1], to, 0);
            let next = f.add_p_imm(to, ROWS_PER_STEP * 4);
            return f.set(to, next);
        };
        for (g, active) in active.into_iter().enumerate() {
            // Adds up which lanes are active in the low 4 bits, and how many above.
            let numbers = f.constant::<S4>([16 + 1, 16 + 2, 16 + 4, 16 + 8]);
            let numbers = f.and(active.expect("there is a filter"), numbers);
            let sum = f.uaddlv_4s(numbers);
            let sum = f.fmov_x_d(sum);
            let lanes = f.and_x_imm(sum, backend::Mask(BitRange { start: 0, len: 4 }));
            let count = f.lsr_x(sum, 4);
            let table = f.constant::<P>(MOVE_TO_FRONT.as_ptr() as u64);
            let order = f.ldr_q_at(table, lanes);
            if let Some((hashes, to)) = hashes {
                let hashes = f.tbl_16b(hashes[g].cast(), order.cast());
                f.str_q_byte(hashes, to, rows.end);
            }
            let numbers = rows.current[g].fixed();
            let numbers = f.tbl_16b(numbers.cast(), order.cast());
            f.str_q_byte(numbers, rows.out, rows.end);
            let end = f.add_x_lsl(rows.end, count, 2);
            f.set(rows.end, end);
        }
    }

    fn both(&mut self, a: Active, b: Active) -> Active {
        match (a, b) {
            (Some(a), Some(b)) => Some(self.f.and(a, b)),
            (a, b) => a.or(b),
        }
    }

    fn count(&mut self, active: [Active; GROUPS], slot: usize) {
        // The slot of a count that's combined with another one isn't the first, and is skipped.
        let sums = self.totals.iter().find_map(|t| match t {
            Total::Count { sums, slots } if slots[0] == slot => Some(sums.clone()),
            _ => None,
        });
        let Some(sums) = sums else { return };
        for (g, active) in active.into_iter().enumerate() {
            let active = active.unwrap_or_else(|| self.f.constant([u32::MAX; 4]));
            let sum = sums[g % sums.len()];
            // Active lanes are -1.
            let next = self.f.sub_4s(sum, active);
            self.f.set(sum, next);
        }
    }

    fn sum(&mut self, group: usize, lanes: Lanes, mask: Active, low: usize, high: Option<usize>) {
        match (lanes, high) {
            (Lanes::Narrow(lanes), None) => self.add(group, lanes, mask, low, true),
            (Lanes::Wide([a, b]), Some(high)) => {
                let lows = self.f.uzp1_4s(a.cast(), b.cast());
                let highs = self.f.uzp2_4s(a.cast(), b.cast());
                self.add(group, lows, mask, low, false);
                self.add(group, highs, mask, high, true);
            }
            _ => unreachable!("only wide values are summed in halves"),
        }
    }

    /// Adds the lanes set in the mask to the running sum for a slot.
    fn add(&mut self, group: usize, lanes: Val<S4>, mask: Active, slot: usize, signed: bool) {
        let sums = self.totals.iter().find_map(|t| match t {
            Total::Sum { sums, slot: s } if *s == slot => Some(sums),
            _ => None,
        });
        let sums = sums.unwrap();
        let sum = sums[group % sums.len()];
        let lanes = mask.map_or(lanes, |mask| self.f.and(lanes, mask));
        let next = if signed { self.f.sadalp_2d(sum, lanes) } else { self.f.uadalp_2d(sum, lanes) };
        self.f.set(sum, next);
    }

    fn add_totals(&mut self, state: Var<P>) {
        for total in std::mem::take(&mut self.totals) {
            let (sum, slots) = match total {
                Total::Count { sums, slots } => {
                    let first = self.f.get(sums[0]);
                    let all = sums[1..].iter().fold(first, |all, sum| self.f.add_4s(all, *sum));
                    (self.f.uaddlv_4s(all), slots)
                }
                Total::Sum { sums, slot } => {
                    let first = self.f.get(sums[0]);
                    let all = sums[1..].iter().fold(first, |all, sum| self.f.add_2d(all, *sum));
                    (self.f.addp_d(all), vec![slot])
                }
            };
            let sum = self.f.fmov_x_d(sum);
            for slot in slots {
                let before = self.f.ldr_x(state, slot * 8);
                let after = self.f.add_x(before, sum);
                self.f.str_x(after, state, slot * 8);
            }
        }
    }
}
