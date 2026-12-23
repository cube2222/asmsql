//! How rows are packed into numbers, so that sorting them only means comparing these. See [`Order`].

use super::{Ending, steps::Steps};
use crate::{Bounds, Code, ExprKind, Field, FieldType, FirstKey, Layout, Packed, SortKey, Step, Type, Value};

/// The bits that a value gets. More than one piece if its number and null don't fit into 64 bits.
type Pieces = Vec<Packed>;

pub struct Packing<'a> {
    keys: Vec<(&'a SortKey, Pieces)>,
    pub key_bits: usize,
    /// Columns that the result needs, by number, apart from those that are keys.
    others: Vec<(usize, Pieces)>,
    pub words: usize,
    /// See [`Order::keeps_best`](crate::Order::keeps_best).
    pub keeps_best: bool,
}

impl<'a> Packing<'a> {
    /// `None` if there's nothing to sort by, so that any order is right. `rows` is the most that there can be.
    pub fn new(ending: &Ending<'a>, rows: usize, bounds: &dyn Fn(usize) -> Bounds) -> Option<Self> {
        let mut bits = 0;
        let mut keys: Vec<(&SortKey, Pieces)> = vec![];
        for key in ending.sort {
            // A key that's the same for all rows, or that comes again, makes no difference.
            if keys.iter().all(|(earlier, _)| earlier.expr != key.expr) {
                let pieces = pieces(range(key, bounds), key.descending, key.nulls_first, &mut bits);
                keys.push((key, pieces));
            }
        }
        let key_bits = bits;
        // Threads only look for the best rows once they have twice as many as needed.
        let keeps_best = ending.limit.is_some_and(|limit| limit.saturating_add(ending.offset) < rows / 2);
        let mut packing = Packing { keys, key_bits, others: vec![], words: 0, keeps_best };
        for number in ending.columns() {
            if packing.key(number).is_none() {
                packing.others.push((number, pieces(bounds(number), false, false, &mut bits)));
            }
        }
        packing.words = bits.div_ceil(64);
        (key_bits > 0).then_some(packing)
    }

    /// The bits of a column that is also a key.
    fn key(&self, number: usize) -> Option<&Pieces> {
        // The number of a float in the order isn't enough to get back which kind of zero or NaN it was.
        let is_same = |key: &SortKey| key.expr.kind == ExprKind::Column(number) && key.expr.ty != Type::Float;
        self.keys.iter().find(|(key, _)| is_same(key)).map(|(_, pieces)| pieces)
    }

    /// See [`Order::first`](crate::Order::first).
    pub fn first_key(&self) -> Option<FirstKey> {
        let (key, pieces) = self.keys.iter().find(|(_, pieces)| pieces.iter().any(|piece| piece.bits > 0))?;
        match key.expr.kind {
            ExprKind::Column(column) if key.expr.ty != Type::Float => Some(FirstKey { column, pieces: pieces.clone() }),
            _ => None,
        }
    }

    /// How many words have bits of keys.
    fn key_words(&self) -> usize {
        self.key_bits.div_ceil(64)
    }

    /// Skips rows in a loop over a batch if their first word shows that they aren't good enough. Returns
    /// whether that's all of the key, so that they don't have to be checked again.
    pub fn keep_best_early(&self, steps: &mut Steps, column: &mut dyn FnMut(&mut Steps, usize) -> Value) -> bool {
        let of = self.key_values(steps, column);
        let word = pack(steps, 0, &of);
        steps.push(Step::KeepBest { words: vec![word] });
        self.key_words() == 1
    }

    /// Adds the steps that append a row to those that are sorted, unless it isn't good enough.
    pub fn append(&self, steps: &mut Steps, is_checked: bool, column: &mut dyn FnMut(&mut Steps, usize) -> Value) {
        let mut of = self.key_values(steps, column);
        for (number, pieces) in &self.others {
            let value = column(steps, *number);
            of.extend(pieces.iter().map(|piece| (value, *piece)));
        }
        let words: Vec<Value> = (0..self.words).map(|word| pack(steps, word, &of)).collect();
        if self.keeps_best && !is_checked {
            steps.push(Step::KeepBest { words: words[..self.key_words()].to_vec() });
        }
        steps.push(Step::Output { cells: words });
    }

    fn key_values(&self, steps: &mut Steps, column: &mut dyn FnMut(&mut Steps, usize) -> Value) -> Vec<(Value, Packed)> {
        let mut of = vec![];
        for (key, pieces) in &self.keys {
            let mut value = steps.expression(&key.expr, column);
            if key.expr.ty == Type::Float {
                value = steps.add(|out| Step::FloatOrder { out, value });
            }
            of.extend(pieces.iter().map(|piece| (value, *piece)));
        }
        of
    }

    /// Adds the steps that get back a column from the words of a row.
    pub fn column(&self, steps: &mut Steps, words: &[Value], number: usize) -> Value {
        let other = || self.others.iter().find(|(other, _)| *other == number).map(|(_, pieces)| pieces);
        let pieces = self.key(number).or_else(other).expect("all columns that the result needs are packed");
        let mut unpack = |packed| steps.add(|out| Step::Unpack { out, words: words.to_vec(), packed });
        match pieces[..] {
            [piece] => unpack(piece),
            [is_null, Packed { code: Code::Distance { from, descending, .. }, start, bits }] => {
                let count = unpack(is_null);
                // All of its numbers are values here.
                let value = unpack(Packed { code: Code::Distance { from, descending, null: None }, start, bits });
                steps.add(|out| Step::NullIfNone { out, value, count })
            }
            _ => unreachable!("only null can have its own bit"),
        }
    }

    pub fn layout(&self) -> Layout {
        let fields = (0..self.words).map(|word| Field { offset: word * 8, ty: FieldType::Int64 }).collect();
        Layout { fields, keys: 0, marker: 0, size: self.words * 8 }
    }
}

/// The numbers that are compared for a key.
fn range(key: &SortKey, bounds: &dyn Fn(usize) -> Bounds) -> Bounds {
    let bounds = key.expr.bounds(bounds);
    if key.expr.ty == Type::Float { Bounds { min: -INFINITY, max: INFINITY + 1, ..bounds } } else { bounds }
}

/// The bits of a float that is infinite. See [`Step::FloatOrder`].
pub const INFINITY: i64 = 0x7ff0 << 48;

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
