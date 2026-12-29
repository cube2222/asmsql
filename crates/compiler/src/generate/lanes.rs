//! Calculations on four rows at once, for loops over a batch.
//!
//! If a result could be out of range, it's calculated with instructions that saturate. They set a flag of
//! the CPU, which only has to be read once, after the loop. In rows that must not fail, one of the operands
//! is replaced by 0 before that.

use super::{calendar::Civil, division, floats};
use crate::{Arithmetic, Bounds, Check, ColumnType, Comparison, Exact, FloatFunction, Type, conversion_can_fail, chance::emit_random_bits};
use backend::{Builder, D2, Q, S4, Val, Var, X};
use std::collections::HashMap;

/// Four rows of a value.
#[derive(Clone, Copy)]
pub enum Lanes {
    Narrow(Val<S4>),
    Wide([Val<D2>; 2]),
    /// All bits of a lane are set for true, and none for false.
    Mask(Val<S4>),
    Constant(i64),
}

/// Rows that are active, or `None` for all.
pub type Active = Option<Val<S4>>;

/// What was already calculated in the current block, so that it doesn't happen twice.
#[derive(Default)]
pub struct Known {
    ands: HashMap<(Val<S4>, Val<S4>), Val<S4>>,
    narrow: HashMap<Val<D2>, Val<S4>>,
    wide: HashMap<Val<S4>, [Val<D2>; 2]>,
    pub civil: HashMap<Val<S4>, Civil>,
}

/// Emits calculations into a block.
pub struct Calculator<'a> {
    pub f: &'a mut Builder,
    pub known: &'a mut Known,
    /// The rows so far where a number was divided by 0, if that can happen.
    pub zeros: Option<Var<S4>>,
}

impl Calculator<'_> {
    /// Numbers with 32 bits. They have to fit.
    pub fn narrow(&mut self, lanes: Lanes) -> Val<S4> {
        match lanes {
            Lanes::Narrow(lanes) => lanes,
            Lanes::Wide([a, b]) => *self.known.narrow.entry(a).or_insert_with(|| self.f.uzp1_4s(a.cast(), b.cast())),
            Lanes::Mask(mask) => self.f.ushr_4s(mask, 31),
            Lanes::Constant(value) => self.f.constant([value as u32; 4]),
        }
    }

    /// Numbers with 64 bits.
    pub fn wide(&mut self, lanes: Lanes) -> [Val<D2>; 2] {
        match lanes {
            Lanes::Wide(lanes) => lanes,
            Lanes::Constant(value) => [self.f.constant([value as u64; 2]); 2],
            Lanes::Narrow(_) | Lanes::Mask(_) => {
                let narrow = self.narrow(lanes);
                self.wide_mask(narrow)
            }
        }
    }

    /// Each lane twice as wide, with its sign, which also works for masks.
    pub fn wide_mask(&mut self, mask: Val<S4>) -> [Val<D2>; 2] {
        *self.known.wide.entry(mask).or_insert_with(|| [self.f.sxtl_2d(mask), self.f.sxtl2_2d(mask)])
    }

    /// All bits of a lane for true, and none for false.
    pub fn mask(&mut self, lanes: Lanes) -> Val<S4> {
        match lanes {
            Lanes::Mask(mask) => mask,
            Lanes::Constant(value) => self.f.constant([if value == 0 { 0 } else { u32::MAX }; 4]),
            Lanes::Narrow(_) | Lanes::Wide(_) => {
                let narrow = self.narrow(lanes);
                self.f.cmtst_4s(narrow, narrow)
            }
        }
    }

    /// The first value where the mask is set, and the second one elsewhere.
    pub fn select(&mut self, mask: Val<S4>, sides: [Lanes; 2], is_narrow: bool) -> Lanes {
        match sides {
            [Lanes::Mask(then), Lanes::Mask(otherwise)] => return Lanes::Mask(self.f.select(mask, then, otherwise)),
            [value, Lanes::Constant(0)] if is_narrow => {
                let value = self.narrow(value);
                return Lanes::Narrow(self.f.and(value, mask));
            }
            [value, Lanes::Constant(0)] => {
                let value = self.wide(value);
                return Lanes::Wide(self.wide_or_zero(value, Some(mask)));
            }
            _ => {}
        }
        if is_narrow {
            let [then, otherwise] = sides.map(|side| self.narrow(side));
            return Lanes::Narrow(self.f.select(mask, then, otherwise));
        }
        let ([then, otherwise], masks) = (sides.map(|side| self.wide(side)), self.wide_mask(mask));
        Lanes::Wide([0, 1].map(|i| self.f.select(masks[i], then[i], otherwise[i])))
    }

    pub fn both(&mut self, a: Active, b: Active) -> Active {
        match (a, b) {
            (Some(a), Some(b)) if a == b => Some(a),
            (Some(a), Some(b)) => Some(*self.known.ands.entry((a, b)).or_insert_with(|| self.f.and(a, b))),
            (a, b) => a.or(b),
        }
    }

    /// 0 in rows that aren't active.
    pub fn or_zero(&mut self, lanes: Val<S4>, active: Active) -> Val<S4> {
        active.map_or(lanes, |active| self.f.and(lanes, active))
    }

    pub fn wide_or_zero(&mut self, lanes: [Val<D2>; 2], active: Active) -> [Val<D2>; 2] {
        let Some(active) = active else { return lanes };
        let masks = self.wide_mask(active);
        [self.f.and(lanes[0], masks[0]), self.f.and(lanes[1], masks[1])]
    }

    pub fn compare(&mut self, op: Comparison, [left, right]: [Lanes; 2], narrow: bool) -> Val<S4> {
        let mask = if narrow {
            let (l, r) = (self.narrow(left), self.narrow(right));
            match op {
                Comparison::Eq | Comparison::Ne => self.f.cmeq_4s(l, r),
                Comparison::Lt => self.f.cmgt_4s(r, l),
                Comparison::Le => self.f.cmge_4s(r, l),
                Comparison::Gt => self.f.cmgt_4s(l, r),
                Comparison::Ge => self.f.cmge_4s(l, r),
            }
        } else {
            let (l, r) = (self.wide(left), self.wide(right));
            let f = &mut *self.f;
            let [a, b] = std::array::from_fn(|i| match op {
                Comparison::Eq | Comparison::Ne => f.cmeq_2d(l[i], r[i]),
                Comparison::Lt => f.cmgt_2d(r[i], l[i]),
                Comparison::Le => f.cmge_2d(r[i], l[i]),
                Comparison::Gt => f.cmgt_2d(l[i], r[i]),
                Comparison::Ge => f.cmge_2d(l[i], r[i]),
            });
            f.uzp1_4s(a.cast(), b.cast())
        };
        if op == Comparison::Ne { self.f.not_q(mask).cast() } else { mask }
    }

    /// `active` are the rows where the result matters.
    pub fn arithmetic(&mut self, op: Arithmetic, lanes: [Lanes; 2], bounds: [Bounds; 2], check: Option<Check>, active: Active) -> Lanes {
        let exact = op.range(bounds[0], bounds[1]);
        let (result, active) = match op {
            Arithmetic::Add | Arithmetic::Subtract => (self.sum(op, lanes, bounds, check, active), active),
            Arithmetic::Multiply => (self.product(lanes, bounds, check, active), None),
            Arithmetic::Divide | Arithmetic::Remainder => return self.division(op, lanes, bounds, check, active),
            Arithmetic::Floor | Arithmetic::Modulo => (self.rounded_down(op, lanes[0], bounds[0], bounds[1].min), active),
            Arithmetic::Power | Arithmetic::Angle => unreachable!("these are for floats"),
            Arithmetic::And | Arithmetic::Or | Arithmetic::Xor => return self.of_bits(op, lanes, bounds),
            Arithmetic::ShiftRight => return self.shifted_right(lanes, bounds),
            Arithmetic::ShiftLeft => (self.shifted_left(lanes, bounds[1], check, active), active),
        };
        check.map_or(result, |check| self.limit(result, exact, check, active))
    }

    fn of_bits(&mut self, op: Arithmetic, sides: [Lanes; 2], bounds: [Bounds; 2]) -> Lanes {
        if bounds.iter().all(|side| side.is_narrow()) {
            let [left, right] = sides.map(|side| self.narrow(side));
            return Lanes::Narrow(match op {
                Arithmetic::And => self.f.and(left, right),
                Arithmetic::Or => self.f.orr(left, right),
                _ => self.f.eor(left, right),
            });
        }
        let ([left, right], f) = (sides.map(|side| self.wide(side)), &mut *self.f);
        Lanes::Wide([0, 1].map(|i| match op {
            Arithmetic::And => f.and(left[i], right[i]),
            Arithmetic::Or => f.orr(left[i], right[i]),
            _ => f.eor(left[i], right[i]),
        }))
    }

    /// There's only an instruction for shifting to the left, by a number that can be negative. It looks at the last 8 bits of that.
    fn shifted_right(&mut self, sides: [Lanes; 2], bounds: [Bounds; 2]) -> Lanes {
        if bounds.iter().all(|side| side.is_narrow()) {
            let ([left, by], f) = (sides.map(|side| self.narrow(side)), &mut *self.f);
            let (most, zero) = (f.constant::<S4>([31; 4]), f.constant::<S4>([0; 4]));
            let by = f.umin_4s(by, most);
            let by = f.sub_4s(zero, by);
            return Lanes::Narrow(f.sshl_4s(left, by));
        }
        let [left, by] = sides.map(|side| self.wide(side));
        Lanes::Wide([0, 1].map(|i| {
            let by = self.most_bits(by[i], bounds[1]);
            self.back(left[i], by)
        }))
    }

    /// Fails for a side that isn't 0 if some of its bits get lost.
    fn shifted_left(&mut self, sides: [Lanes; 2], by_bounds: Bounds, check: Option<Check>, active: Active) -> Lanes {
        let [left, by] = sides.map(|side| self.wide(side));
        if check.is_none() {
            return Lanes::Wide([0, 1].map(|i| self.f.ushl_2d(left[i], by[i])));
        }
        let (mut results, mut wrong) = (left, left);
        for i in [0, 1] {
            let limited = self.most_bits(by[i], by_bounds);
            results[i] = self.f.ushl_2d(left[i], limited);
            let back = self.back(results[i], limited);
            let mut lost = self.f.eor(back, left[i]);
            if limited != by[i] {
                let more: Val<D2> = self.f.eor(limited, by[i]);
                lost = self.f.orr(lost, more);
            }
            let (is_lost, is_there) = (self.f.cmtst_2d(lost, lost), self.f.cmtst_2d(left[i], left[i]));
            wrong[i] = self.f.and(is_lost, is_there);
        }
        let wrong = self.f.uzp1_4s(wrong[0].cast(), wrong[1].cast());
        self.fail(wrong, active);
        Lanes::Wide(results)
    }

    /// The same number of bits, but 63 instead of a larger or a negative one.
    fn most_bits(&mut self, by: Val<D2>, bounds: Bounds) -> Val<D2> {
        if Exact::from(bounds).fits(Bounds::new(0, 63)) {
            return by;
        }
        let f = &mut *self.f;
        let (first, most) = (f.constant::<D2>([64; 2]), f.constant::<D2>([63; 2]));
        let is_too_large = f.cmhs_2d(by, first);
        f.select(is_too_large, most, by)
    }

    /// Moves them to the right by up to 63 bits.
    fn back(&mut self, lanes: Val<D2>, by: Val<D2>) -> Val<D2> {
        let zero = self.f.constant::<D2>([0; 2]);
        let by = self.f.sub_2d(zero, by);
        self.f.sshl_2d(lanes, by)
    }

    fn sum(&mut self, op: Arithmetic, lanes: [Lanes; 2], bounds: [Bounds; 2], check: Option<Check>, active: Active) -> Lanes {
        let (exact, subtract) = (op.range(bounds[0], bounds[1]), op == Arithmetic::Subtract);
        let is_narrow = bounds.iter().all(|b| b.is_narrow());
        let must_be_narrow = check.is_some_and(|check| Bounds::new(check.min, check.max).is_narrow());
        if is_narrow && !exact.fits(NARROW) && !must_be_narrow {
            let (l, r, f) = (self.narrow(lanes[0]), self.narrow(lanes[1]), &mut *self.f);
            return Lanes::Wide(if subtract { [f.ssubl_2d(l, r), f.ssubl2_2d(l, r)] } else { [f.saddl_2d(l, r), f.saddl2_2d(l, r)] });
        }
        if is_narrow {
            let saturate = !exact.fits(NARROW);
            let (l, r) = (self.narrow(lanes[0]), self.narrow(lanes[1]));
            let r = self.or_zero(r, active.filter(|_| saturate));
            return Lanes::Narrow(match (saturate, subtract) {
                (false, false) => self.f.add_4s(l, r),
                (false, true) => self.f.sub_4s(l, r),
                (true, false) => self.f.sqadd_4s(l, r),
                (true, true) => self.f.sqsub_4s(l, r),
            });
        }
        let saturate = check.is_some() && !exact.fits(Bounds::ANY);
        let (l, r) = (self.wide(lanes[0]), self.wide(lanes[1]));
        let r = self.wide_or_zero(r, active.filter(|_| saturate));
        let f = &mut *self.f;
        Lanes::Wide(std::array::from_fn(|i| match (saturate, subtract) {
            (false, false) => f.add_2d(l[i], r[i]),
            (false, true) => f.sub_2d(l[i], r[i]),
            (true, false) => f.sqadd_2d(l[i], r[i]),
            (true, true) => f.sqsub_2d(l[i], r[i]),
        }))
    }

    /// Every row that isn't active gets 0 if the result is checked. That's certainly within the limits.
    fn product(&mut self, [left, right]: [Lanes; 2], bounds: [Bounds; 2], check: Option<Check>, active: Active) -> Lanes {
        let exact = Arithmetic::Multiply.range(bounds[0], bounds[1]);
        let saturate = !exact.fits(Bounds::ANY);
        let active = active.filter(|_| check.is_some());
        match bounds.map(|b| b.is_narrow()) {
            [true, true] => {
                let (l, mut r) = (self.narrow(left), self.narrow(right));
                r = self.or_zero(r, active);
                if exact.fits(NARROW) {
                    Lanes::Narrow(self.f.mul_4s(l, r))
                } else {
                    Lanes::Wide([self.f.smull_2d(l, r), self.f.smull2_2d(l, r)])
                }
            }
            // Units of time are like this.
            [true, false] if let Lanes::Constant(factor) = right && factor != 0 && !saturate && NARROW.contains((factor >> factor.trailing_zeros()) as i128) => {
                let shift = factor.trailing_zeros();
                let (l, r) = (self.narrow(left), self.f.constant([(factor >> shift) as u32; 4]));
                let l = self.or_zero(l, active);
                let by = self.f.constant([shift as u64; 2]);
                let products = [self.f.smull_2d(l, r), self.f.smull2_2d(l, r)];
                Lanes::Wide(products.map(|product| self.f.ushl_2d(product, by)))
            }
            [false, true] => self.wide_by_narrow(left, right, bounds[1], saturate, active),
            [true, false] => self.wide_by_narrow(right, left, bounds[0], saturate, active),
            [false, false] => self.wide_by_wide(left, right, saturate, active),
        }
    }

    /// Multiplies each half of the wide number separately.
    fn wide_by_narrow(&mut self, left: Lanes, right: Lanes, bounds: Bounds, saturate: bool, active: Active) -> Lanes {
        let ([a, b], r) = (self.wide(left), self.narrow(right));
        let r = self.or_zero(r, active);
        let f = &mut *self.f;
        let (low, high) = (f.uzp1_4s(a.cast(), b.cast()), f.uzp2_4s(a.cast(), b.cast()));
        let mut highs = [f.smull_2d(high, r), f.smull2_2d(high, r)];
        let lows = if bounds.min >= 0 {
            let lows = [f.umull_2d(low, r), f.umull2_2d(low, r)];
            highs = std::array::from_fn(|i| f.usra_2d(highs[i], lows[i], 32));
            lows
        } else {
            // This takes the low half as a signed number. If its first bit is set, that's 2^32 too little.
            let lows = [f.smull_2d(low, r), f.smull2_2d(low, r)];
            let negative = f.sshr_4s(low, 31);
            let missing = f.and(negative, r);
            highs = std::array::from_fn(|i| f.ssra_2d(highs[i], lows[i], 32));
            highs = [f.saddw_2d(highs[0], missing), f.saddw2_2d(highs[1], missing)];
            lows
        };
        if saturate {
            // The result fits if its high half does.
            let first = f.sqxtn_2s(highs[0]);
            f.sqxtn2_4s(first, highs[1]);
        }
        Lanes::Wide(std::array::from_fn(|i| f.trn1_4s(lows[i].cast(), highs[i].cast()).cast()))
    }

    /// There's no SIMD instruction for this.
    fn wide_by_wide(&mut self, left: Lanes, right: Lanes, saturate: bool, active: Active) -> Lanes {
        let (l, r) = (self.wide(left), self.wide(right));
        let r = self.wide_or_zero(r, active);
        let f = &mut *self.f;
        Lanes::Wide(std::array::from_fn(|i| {
            let l = [f.fmov_x_d(l[i].cast()), f.umov_x_high(l[i])];
            let r = [f.fmov_x_d(r[i].cast()), f.umov_x_high(r[i])];
            let products = [f.mul_x(l[0], r[0]), f.mul_x(l[1], r[1])];
            if saturate {
                // If a product fits, its high half only has copies of the sign. Then this is 0.
                let wrong: [Val<X>; 2] = std::array::from_fn(|lane| {
                    let high = f.smulh_x(l[lane], r[lane]);
                    let sign = f.asr_x(products[lane], 63);
                    f.eor_x(high, sign)
                });
                let wrong = vector(f, wrong);
                let most = f.constant::<D2>([u64::MAX; 2]);
                f.uqadd_2d(wrong, most);
            }
            vector(f, products)
        }))
    }

    /// There are no SIMD instructions for this. Floats have the right result if the numbers aren't too large.
    fn division(&mut self, op: Arithmetic, [left, right]: [Lanes; 2], bounds: [Bounds; 2], check: Option<Check>, active: Active) -> Lanes {
        if check.is_some() && bounds[1].contains(0) {
            let is_zero = self.compare(Comparison::Eq, [right, Lanes::Constant(0)], bounds[1].is_narrow());
            let is_zero = self.both(active, Some(is_zero)).unwrap();
            let zeros = self.zeros.expect("something is divided");
            let next = self.f.orr(zeros, is_zero);
            self.f.set(zeros, next);
        }
        let (l, r) = (self.wide(left), self.wide(right));
        let is_exact = bounds.iter().all(|side| Exact::from(*side).fits(division::EXACT));
        let lanes = std::array::from_fn(|i| {
            if is_exact {
                return division::divided_lanes(self.f, op, l[i], r[i], bounds[1]);
            }
            let f = &mut *self.f;
            let l = [f.fmov_x_d(l[i].cast()), f.umov_x_high(l[i])];
            let r = [f.fmov_x_d(r[i].cast()), f.umov_x_high(r[i])];
            let results = std::array::from_fn(|lane| division::divided(f, op, l[lane], r[lane], bounds[1]));
            vector(f, results)
        });
        let exact = op.results(bounds[0], bounds[1]);
        match check {
            Some(check) if !exact.fits(Bounds::new(check.min, check.max)) => {
                if !exact.fits(Bounds::ANY) {
                    // Only the smallest number divided by -1 doesn't fit in 64 bits.
                    let (min, one) = (Lanes::Constant(i64::MIN), Lanes::Constant(-1));
                    let sides = [self.compare(Comparison::Eq, [left, min], false), self.compare(Comparison::Eq, [right, one], false)];
                    let wrong = self.f.and(sides[0], sides[1]);
                    self.fail(wrong, active);
                }
                self.limit(Lanes::Wide(lanes), exact, check, active)
            }
            _ => Lanes::Wide(lanes),
        }
    }

    /// [`Arithmetic::Floor`] or [`Arithmetic::Modulo`]. As for single numbers, flipping the bits of negative ones is what
    /// rounds them down.
    fn rounded_down(&mut self, op: Arithmetic, lanes: Lanes, bounds: Bounds, divisor: i64) -> Lanes {
        let has_sign = bounds.min < 0;
        if bounds.is_narrow() && NARROW.contains(divisor as i128) {
            let numbers = self.narrow(lanes);
            let f = &mut *self.f;
            let sign = has_sign.then(|| f.sshr_4s(numbers, 31));
            let size = sign.map_or(numbers, |sign| f.eor(numbers, sign));
            let size = division::by_constant_lanes(f, size, divisor as u32);
            let quotient = sign.map_or(size, |sign| f.eor(size, sign));
            if op == Arithmetic::Floor {
                return Lanes::Narrow(quotient);
            }
            let divisor = f.constant([divisor as u32; 4]);
            let before = f.mul_4s(quotient, divisor);
            return Lanes::Narrow(f.sub_4s(numbers, before));
        }
        let lanes = self.wide(lanes);
        let f = &mut *self.f;
        // Shifting also rounds down, and leaves smaller numbers.
        let shift = divisor.trailing_zeros() as usize;
        let odd = divisor >> shift;
        let is_exact = Exact { min: bounds.min as i128 >> shift, max: bounds.max as i128 >> shift }.fits(division::EXACT);
        Lanes::Wide(lanes.map(|numbers| {
            if !is_exact {
                let numbers = [f.fmov_x_d(numbers.cast()), f.umov_x_high(numbers)];
                let results = numbers.map(|number| division::rounded_down(f, op, number, divisor));
                return vector(f, results);
            }
            let shifted = if shift == 0 { numbers } else { f.sshr_2d(numbers, shift) };
            let sign = has_sign.then(|| f.sshr_2d(shifted, 63));
            let size = sign.map_or(shifted, |sign| f.eor(shifted, sign));
            let of_size = if op == Arithmetic::Floor { Arithmetic::Divide } else { Arithmetic::Remainder };
            let divisors = f.constant::<D2>([odd as u64; 2]);
            let mut result = division::divided_lanes(f, of_size, size, divisors, Bounds::constant(odd));
            if let Some(sign) = sign {
                result = f.eor(result, sign);
            }
            if op == Arithmetic::Floor {
                return result;
            }
            if let Some(sign) = sign {
                // What was left counts from the other end.
                let more: Val<D2> = f.and(sign, divisors);
                result = f.add_2d(result, more);
            }
            if shift == 0 {
                return result;
            }
            let (by, bits) = (f.constant::<D2>([shift as u64; 2]), f.constant::<D2>([(1 << shift) - 1; 2]));
            let (high, low) = (f.ushl_2d(result, by), f.and::<D2>(numbers, bits));
            f.orr(high, low)
        }))
    }

    /// Fails if a lane of the mask is set in a row that is active.
    fn fail(&mut self, wrong: Val<S4>, active: Active) {
        let wrong = self.both(Some(wrong), active).unwrap();
        let most = self.f.constant::<D2>([u64::MAX; 2]);
        self.f.uqadd_2d(wrong.cast(), most);
    }

    /// The numbers without their signs, which have to fit. `is_narrow` is about these, and the result as well.
    pub fn abs(&mut self, lanes: Lanes, is_narrow: bool) -> Lanes {
        if is_narrow {
            let lanes = self.narrow(lanes);
            return Lanes::Narrow(self.f.abs_4s(lanes));
        }
        Lanes::Wide(self.wide(lanes).map(|lanes| self.f.abs_2d(lanes)))
    }

    /// How many of the 64 bits of each number are 1.
    pub fn count_bits(&mut self, lanes: Lanes) -> Lanes {
        let (lanes, f) = (self.wide(lanes), &mut *self.f);
        Lanes::Wide(lanes.map(|numbers| {
            let bytes = f.cnt_16b(numbers.cast());
            let pairs = f.uaddlp_8h(bytes);
            let halves = f.uaddlp_4s(pairs);
            f.uaddlp_2d(halves)
        }))
    }

    pub fn random_bits(&mut self, lanes: Lanes, key: i64) -> Lanes {
        Lanes::Wide(self.wide(lanes).map(|numbers| emit_random_bits(self.f, numbers, key)))
    }

    pub fn of_float(&mut self, function: FloatFunction, value: Lanes, ty: ColumnType) -> Lanes {
        if ty == ColumnType::Int32 {
            let floats = self.narrow(value);
            return Lanes::Narrow(floats::of_narrow(self.f, function, floats));
        }
        Lanes::Wide(self.wide(value).map(|floats| floats::of_wide(self.f, function, floats)))
    }

    pub fn float_arithmetic(&mut self, op: Arithmetic, [left, right]: [Lanes; 2], ty: ColumnType) -> Lanes {
        let divisor = if let Lanes::Constant(bits) = right && ty == ColumnType::Int64 { Some(f64::from_bits(bits as u64)) } else { None };
        self.of_floats([left, right], ty, |f, [left, right]| floats::arithmetic(f, op, ty, left, right, divisor))
    }

    pub fn compare_floats(&mut self, op: Comparison, sides: [Lanes; 2], ty: ColumnType, right_can_be_nan: bool) -> Val<S4> {
        match self.of_floats(sides, ty, |f, [left, right]| floats::compare(f, op, ty, left, right, right_can_be_nan)) {
            Lanes::Wide([a, b]) => self.f.uzp1_4s(a.cast(), b.cast()),
            lanes => self.narrow(lanes),
        }
    }

    /// Calculates each vector of the result from one of both sides.
    fn of_floats(&mut self, sides: [Lanes; 2], ty: ColumnType, mut calculate: impl FnMut(&mut Builder, [Val<Q>; 2]) -> Val<Q>) -> Lanes {
        if ty == ColumnType::Int32 {
            let sides = sides.map(|side| self.narrow(side).cast());
            return Lanes::Narrow(calculate(self.f, sides).cast());
        }
        let sides = sides.map(|side| self.wide(side));
        Lanes::Wide([0, 1].map(|i| calculate(self.f, sides.map(|side| side[i].cast())).cast()))
    }

    /// `active` are the rows where the result matters. `is_narrow` says whether the value fits in 32 bits.
    pub fn convert(&mut self, value: Lanes, is_narrow: bool, from: Type, to: Type, active: Active) -> Lanes {
        if !from.is_float() {
            if is_narrow && to == Type::Float32 && from.scale() == 0 {
                let numbers = self.narrow(value);
                return Lanes::Narrow(self.f.scvtf_4s(numbers));
            }
            let floats = self.wide(value).map(|numbers| floats::from_numbers(self.f, numbers, from.scale()));
            return if to == Type::Float32 { Lanes::Narrow(floats::narrowed(self.f, floats)) } else { Lanes::Wide(floats) };
        }
        let floats = if from == Type::Float32 {
            let narrow = self.narrow(value);
            floats::widened(self.f, narrow)
        } else {
            self.wide(value)
        };
        if !conversion_can_fail(from, to) {
            return Lanes::Wide(floats);
        }
        if to == Type::Float32 {
            let wrong = floats.map(|floats| floats::is_too_large(self.f, floats));
            let wrong = self.f.uzp1_4s(wrong[0].cast(), wrong[1].cast());
            self.fail(wrong, active);
            return Lanes::Narrow(floats::narrowed(self.f, floats));
        }
        let [a, b] = floats.map(|floats| floats::to_numbers(self.f, floats, to));
        let fits = self.f.uzp1_4s(a.1.cast(), b.1.cast());
        let wrong = self.f.not_q(fits).cast();
        self.fail(wrong, active);
        Lanes::Wide([a.0, b.0])
    }

    /// Fails if a result isn't within the limits, and makes it as narrow as they are. `exact` is what the
    /// result could be, if nothing was cut off.
    pub fn limit(&mut self, lanes: Lanes, exact: Exact, check: Check, active: Active) -> Lanes {
        let limits = Bounds::new(check.min, check.max);
        if limits.min >= 0 || limits.max < 0 {
            // Everything below relies on 0 being fine, and on a lower limit that's negative, because its distance from the smallest number has no room otherwise.
            let is_narrow = exact.fits(NARROW);
            for (op, limit) in [(Comparison::Lt, limits.min), (Comparison::Gt, limits.max)] {
                let wrong = self.compare(op, [lanes, Lanes::Constant(limit)], is_narrow);
                self.fail(wrong, active);
            }
            return lanes;
        }
        match lanes {
            Lanes::Constant(value) if !NARROW.contains(value as i128) => {
                let lanes = Lanes::Wide(self.wide(lanes));
                self.limit(lanes, exact, check, active)
            }
            Lanes::Wide(lanes) if limits == NARROW => {
                let [a, b] = self.wide_or_zero(lanes, active);
                let first = self.f.sqxtn_2s(a);
                Lanes::Narrow(self.f.sqxtn2_4s(first, b))
            }
            // Adding or subtracting a constant saturates if the number is beyond the limit.
            Lanes::Wide(lanes) => {
                let possible = exact.within(Bounds::ANY);
                for lanes in self.wide_or_zero(lanes, active) {
                    if possible.max > limits.max {
                        let rest = self.f.constant([(i64::MAX - limits.max) as u64; 2]);
                        self.f.sqadd_2d(lanes, rest);
                    }
                    if possible.min < limits.min {
                        let rest = self.f.constant([(limits.min - i64::MIN) as u64; 2]);
                        self.f.sqsub_2d(lanes, rest);
                    }
                }
                Lanes::Wide(lanes)
            }
            _ => {
                let (lanes, possible) = (self.narrow(lanes), exact.within(NARROW));
                let tested = self.or_zero(lanes, active);
                if possible.max > limits.max {
                    let rest = self.f.constant([(NARROW.max - limits.max) as u32; 4]);
                    self.f.sqadd_4s(tested, rest);
                }
                if possible.min < limits.min {
                    let rest = self.f.constant([(limits.min - NARROW.min) as u32; 4]);
                    self.f.sqsub_4s(tested, rest);
                }
                Lanes::Narrow(lanes)
            }
        }
    }
}

const NARROW: Bounds = Bounds { min: i32::MIN as i64, max: i32::MAX as i64, nullable: false };

fn vector(f: &mut Builder, [low, high]: [Val<X>; 2]) -> Val<D2> {
    let low = f.fmov_d_x(low);
    f.ins_high(low.cast(), high)
}
