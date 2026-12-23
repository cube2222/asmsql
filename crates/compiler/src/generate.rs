//! Generates the code of a pipeline.
//!
//! Each step handles 8 rows, in two groups of 4. A mask with one 32-bit lane per row says which
//! rows are active. What a value looks like in registers is only decided here, while generating.

use crate::{ColumnType, Comparison, Pipeline, Step, Value};
use backend::{Builder, Cond, D2, Function, P, S4, Val, Var, X};
use std::{array::from_fn, collections::HashMap};

pub const ROWS_PER_STEP: usize = 8;
const GROUPS: usize = 2;

/// One column of a batch.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ColumnBatch {
    /// A value for each row, with anything in place of nulls. They don't have to be aligned, and
    /// it must be possible to read up to the next multiple of [`ROWS_PER_STEP`].
    pub values: *const u8,
    /// A bit for each row, set if it isn't null. Only used by the code for batches with nulls.
    pub valid: *const u8,
}

/// Generated code for a pipeline. Takes the columns of a batch, the number of rows, and the state.
/// Returns 0, as nothing can fail yet.
pub type PipelineFn = unsafe extern "C" fn(*const ColumnBatch, usize, *mut i64) -> u64;

/// Four rows of a value.
#[derive(Clone, Copy)]
enum Lanes {
    Narrow(Val<S4>),
    Wide([Val<D2>; 2]),
    /// All bits of a lane are set for true, and none for false.
    Mask(Val<S4>),
}

/// Four rows of a value that may be null.
#[derive(Clone, Copy)]
struct Group {
    lanes: Lanes,
    /// Where it isn't null, or `None` if it never is.
    valid: Option<Val<S4>>,
}

/// Rows that are active, or `None` for all.
type Active = Option<Val<S4>>;

struct Input {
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

struct Generator<'a> {
    pipeline: &'a Pipeline,
    f: Builder,
    inputs: Vec<Input>,
    totals: Vec<Total>,
}

impl Pipeline {
    /// `nulls` says whether batches may contain nulls. Without them, the code is faster.
    pub fn generate(&self, nulls: bool) -> Function {
        let mut f = Builder::new();
        let (columns, rows, state) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
        let inputs = self.columns.iter().enumerate().map(|(i, column)| {
            let mut pointer = |field| {
                let pointer = f.ldr_p(columns, i * size_of::<ColumnBatch>() + field);
                f.variable(pointer)
            };
            let values = pointer(0);
            Input { values, valid: (nulls && column.nullable).then(|| pointer(8)), ty: column.ty }
        });
        let inputs = inputs.collect();
        let mut g = Generator { pipeline: self, f, inputs, totals: vec![] };
        g.start_totals();
        g.steps(rows);
        g.add_totals(state);
        let ok = g.f.mov_x_imm(0);
        g.f.ret(ok);
        g.f.finish()
    }
}

impl Generator<'_> {
    fn all_steps(&self) -> impl Iterator<Item = Step> + use<'_> {
        self.pipeline.loops.iter().flat_map(|l| &l.steps).copied()
    }

    fn start_totals(&mut self) {
        let sums = self.all_steps().filter(|s| matches!(s, Step::Sum { .. })).count();
        // With little else to do, a single running sum would be what the loop waits for.
        let parts = if sums > 1 { 1 } else { GROUPS };
        let zero = self.f.constant::<D2>([0; 2]);
        let mut slots = vec![];
        for step in self.all_steps() {
            if let Step::Sum { low, high, .. } = step {
                slots.push(low);
                slots.extend(high);
            }
        }
        for slot in slots {
            let sums = (0..parts).map(|_| self.f.variable(zero)).collect();
            self.totals.push(Total::Sum { sums, slot });
        }
        let mut counts: Vec<(Option<usize>, Vec<usize>)> = vec![];
        for step in self.all_steps() {
            // Values that can't be null here are counted together with the rows.
            let (what, slot) = match step {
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
        let column = self.all_steps().find_map(|s| match s {
            Step::Column { out, column } if out == value => Some(column),
            _ => None,
        });
        column.filter(|&c| self.inputs[c].valid.is_some())
    }

    fn steps(&mut self, rows: Var<X>) {
        let left = self.f.get(rows);
        let left = self.f.variable(left);
        let (rest, done) = (self.f.label(), self.f.label());
        self.f.branch_x_imm(left, Cond::Lt, ROWS_PER_STEP, rest);

        let start = self.f.place_here();
        self.step([None; GROUPS]);
        for i in 0..self.inputs.len() {
            let Input { values, valid, ty } = self.inputs[i];
            let next = self.f.add_p_imm(values, ROWS_PER_STEP * ty.width());
            self.f.set(values, next);
            if let Some(valid) = valid {
                let next = self.f.add_p_imm(valid, 1);
                self.f.set(valid, next);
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
        for step in self.all_steps().collect::<Vec<_>>() {
            match step {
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
            }
        }
    }

    fn column(&mut self, column: usize) -> [Group; GROUPS] {
        let Input { values, valid, ty } = self.inputs[column];
        let f = &mut self.f;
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
        let f = &mut self.f;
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
