//! How rows are packed into numbers, so that sorting them only means comparing these. See [`Order`].

use super::{Ending, filter::column, numbers, steps::{ColumnStep, Steps}};
use crate::{Bounds, Code, Expr, Field, FieldType, FirstKey, Layout, Merge, Packed, SortKey, Step, Type, Value};

/// The bits that a value gets. More than one piece if its number and null don't fit into 64 bits.
type Pieces = Vec<Packed>;

pub struct Packing {
    keys: Vec<(SortKey, Pieces)>,
    pub key_bits: usize,
    /// What the result needs of the input, apart from the keys.
    others: Vec<(Expr, Pieces)>,
    pub words: usize,
    /// See [`Order::keeps_best`](crate::Order::keeps_best).
    pub keeps_best: bool,
}

impl Packing {
    /// `None` if there's nothing to sort by, so that any order is right. `rows` is the most that there can be, and
    /// `can_fail` says whether something before sorting can fail for some of them.
    pub fn new(ending: &Ending, rows: usize, can_fail: bool, bounds: &dyn Fn(usize) -> Bounds) -> Option<Self> {
        let mut bits = 0;
        let mut keys: Vec<(SortKey, Pieces)> = vec![];
        for &SortKey { ref expr, descending, nulls_first } in ending.sort {
            let expr = expr.simplified(bounds);
            let expr = if expr.ty.is_float() { expr.float_order() } else { expr };
            // A key that comes again makes no difference.
            if keys.iter().all(|(earlier, _)| earlier.expr != expr) {
                let pieces = pieces(expr.bounds(bounds), descending, nulls_first, &mut bits);
                keys.push((SortKey { expr, descending, nulls_first }, pieces));
            }
        }
        // Neither does one that's the same for all rows. But errors count for all rows if there's an order, and only
        // the statistics know that there is none.
        if keys.iter().any(|(key, _)| can_fail || key.expr.can_fail(bounds)) {
            bits = bits.max(1);
        }
        let key_bits = bits;
        // Threads only look for the best rows once they have twice as many as needed.
        let keeps_best = ending.limit.is_some_and(|limit| limit.saturating_add(ending.offset) < rows / 2);
        let mut packing = Packing { keys, key_bits, others: vec![], words: 0, keeps_best };
        for number in ending.outputs.iter().flat_map(|output| numbers(output, bounds)) {
            for input in number.inputs() {
                if packing.pieces(input).is_none() {
                    packing.others.push((input.clone(), pieces(input.bounds(bounds), false, false, &mut bits)));
                }
            }
        }
        packing.words = bits.div_ceil(64);
        (key_bits > 0).then_some(packing)
    }

    /// Where something is that the result needs. It can also be a key. Not for floats, because the number for the order
    /// isn't enough to get back which kind of zero or NaN it was.
    fn pieces(&self, input: &Expr) -> Option<&Pieces> {
        let key = self.keys.iter().find(|(key, _)| key.expr == *input).map(|(_, pieces)| pieces);
        key.or_else(|| self.others.iter().find(|(other, _)| other == input).map(|(_, pieces)| pieces))
    }

    /// See [`Order::first`](crate::Order::first).
    pub fn first_key(&self, bounds: &dyn Fn(usize) -> Bounds) -> Option<FirstKey> {
        let (key, pieces) = self.keys.iter().find(|(_, pieces)| pieces.iter().any(|piece| piece.bits > 0))?;
        let column = column(&key.expr)?;
        Some(FirstKey { column, bounds: bounds(column), pieces: pieces.clone() })
    }

    /// How many words have bits of keys.
    fn key_words(&self) -> usize {
        self.key_bits.div_ceil(64)
    }

    /// Skips rows in a loop over a batch if their first word shows that they aren't good enough.
    pub fn keep_best_early(&self, steps: &mut Steps, column: &mut ColumnStep) {
        let of = self.key_values(steps, column);
        let word = pack(steps, 0, &of);
        steps.push(Step::KeepBest { words: vec![word] });
    }

    /// Whether that's all of the key, so that they don't have to be checked again.
    pub fn is_checked_early(&self) -> bool {
        self.key_words() == 1
    }

    /// Adds the steps that append a row to those that are sorted, unless it isn't good enough.
    pub fn append(&self, steps: &mut Steps, is_checked: bool, column: &mut ColumnStep) {
        let mut of = self.key_values(steps, column);
        let mut others = self.others.iter().peekable();
        let mut words = vec![];
        for word in 0..self.words {
            // Only gets the columns of this word, so that not all of them need a register at the same time.
            while let Some((input, pieces)) = others.next_if(|(_, pieces)| pieces[0].start / 64 == word) {
                let value = column(steps, input);
                of.extend(pieces.iter().map(|piece| (value, *piece)));
            }
            words.push(pack(steps, word, &of));
            if self.keeps_best && !is_checked && words.len() == self.key_words() {
                steps.push(Step::KeepBest { words: words.clone() });
            }
        }
        steps.push(Step::Output { cells: words });
    }

    fn key_values(&self, steps: &mut Steps, column: &mut ColumnStep) -> Vec<(Value, Packed)> {
        let mut of = vec![];
        for (key, pieces) in &self.keys {
            let value = steps.expression(&key.expr, column);
            of.extend(pieces.iter().map(|piece| (value, *piece)));
        }
        of
    }

    /// Adds the steps that get something with these bounds back from the words of a row. `loaded` has those that were
    /// needed so far.
    pub fn input(&self, steps: &mut Steps, loaded: &mut [Option<Value>], input: &Expr, bounds: Bounds) -> Value {
        let pieces = self.pieces(input).expect("everything that the result needs is packed");
        let mut unpack = |packed: Packed, bounds| {
            let mut load = |word: usize| *loaded[word].get_or_insert_with(|| steps.add(|out| Step::Field { out, field: word }));
            let words = packed.words().map(&mut load).collect();
            let packed = Packed { start: packed.start % 64, ..packed };
            steps.add_bounded(bounds, |out| Step::Unpack { out, words, packed })
        };
        match pieces[..] {
            [piece] => unpack(piece, bounds),
            [is_null, Packed { code: Code::Distance { from, descending, .. }, start, bits }] => {
                let count = unpack(is_null, Type::Boolean.limits());
                // All of its numbers are values here.
                let packed = Packed { code: Code::Distance { from, descending, null: None }, start, bits };
                let value = unpack(packed, Bounds { nullable: false, ..bounds });
                steps.add_bounded(bounds, |out| Step::NullIfNone { out, value, count })
            }
            _ => unreachable!("only null can have its own bit"),
        }
    }

    pub fn layout(&self) -> Layout {
        let fields = (0..self.words).map(|word| Field { offset: word * 8, ty: FieldType::Int64, merge: Merge::Same }).collect();
        Layout { fields, keys: 0, marker: 0, size: self.words * 8 }
    }
}

fn pieces(bounds: Bounds, descending: bool, nulls_first: bool, end: &mut usize) -> Pieces {
    let range = bounds.max.wrapping_sub(bounds.min) as u64;
    let mut piece = |code, largest: u64| {
        let (start, bits) = (*end, 64 - largest.leading_zeros() as usize);
        *end += bits;
        Packed { code, start, bits }
    };
    let from = if descending { bounds.max } else { bounds.min };
    if !bounds.nullable {
        return vec![piece(Code::Distance { from, descending, null: None }, range)];
    }
    let Some(largest) = range.checked_add(1) else {
        let is_null = piece(Code::Null { last: !nulls_first }, 1);
        return vec![is_null, piece(Code::Distance { from, descending, null: Some(0) }, range)];
    };
    // If null is the first number, all others move up by one.
    let (from, null) = match (nulls_first, descending) {
        (false, _) => (from, largest),
        (true, false) => (from.wrapping_sub(1), 0),
        (true, true) => (from.wrapping_add(1), 0),
    };
    vec![piece(Code::Distance { from, descending, null: Some(null) }, largest)]
}

fn pack(steps: &mut Steps, word: usize, of: &[(Value, Packed)]) -> Value {
    let of = of.iter().filter(|(_, piece)| piece.bits > 0 && piece.words().contains(&word)).copied().collect();
    steps.add(|out| Step::Pack { out, word, of })
}
