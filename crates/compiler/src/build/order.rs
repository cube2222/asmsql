//! How rows are packed into numbers, so that sorting them only means comparing these. See [`Order`].

use super::{Ending, filter::column, numbers, steps::{ColumnStep, Steps}, windows::BestRows};
use crate::{
    BestOfGroups, BestText, Bounds, Code, Estimate, Expr, ExprKind, Field, FieldType, FirstKey, FirstText, KeyEnd, KeyText, Layout, Merge, Packed, SortKey, Step, TextFunction, Type, Value,
};

/// The bits that a value gets. More than one piece if its number and null don't fit into 64 bits.
type Pieces = Vec<Packed>;

#[derive(Debug)]
pub struct Packing {
    keys: Vec<Key>,
    pub key_bits: usize,
    /// What the result needs of the input, apart from the keys. For strings, this is only whether they are null.
    others: Vec<(Expr, Pieces)>,
    /// The strings of a row, keys or not, and the first of the two words that each one has at the end of the row. Results of functions that
    /// [aren't text](TextFunction::has_second_number) can also be among them, because they have two numbers as well.
    strings: Vec<(Expr, usize)>,
    pub words: usize,
    /// How many bits all keys take up to this one, and how many of them are text.
    ends: Vec<(usize, usize)>,
    /// See [`Order::keeps_best`](crate::Order::keeps_best).
    pub keeps_best: bool,
    /// If only the best rows of each partition are needed, and the word where each row gets its place in the table.
    best: Option<(BestRows, usize)>,
    /// Which word has the first number of the text that's ready before, see [`Ending::text`].
    pub text: Option<usize>,
}

#[derive(Clone, Debug)]
struct Key {
    expr: Expr,
    /// Which one it is among those that the rows are sorted by.
    position: usize,
    descending: bool,
    /// What's packed for it: the key itself, or a number for its first bytes if it's text. This is the function for that.
    number: Expr,
    first_bytes: Option<TextFunction>,
    pieces: Pieces,
    can_fail: bool,
}

/// Adds the step that loads a word of a row, unless it's there already.
pub type WordStep<'a> = dyn FnMut(&mut Steps, usize) -> Value + 'a;

/// With fewer bits, the first bytes of a string aren't worth much, so they start in a new word.
const FEWEST_BITS: usize = 8;

impl Packing {
    /// `None` if there's nothing to sort by, so that any order is right, unless it's for window functions. `rows` is about how many there are,
    /// and `can_fail` says whether something before sorting can fail for some of them. `needed` is what comes after it needs of each row.
    pub fn new(ending: &Ending, needed: Vec<Expr>, rows: Estimate, can_fail: bool, bounds: &dyn Fn(usize) -> Bounds) -> Option<Self> {
        Packing::starting_at(0, ending, needed, rows, can_fail, bounds)
    }

    /// For the best row of each group, see [`best`](super::best). Here, the largest one comes first, and every row starts with a 1. The last key has to be the place.
    pub fn of_best(order: &[SortKey], values: &[Expr], bounds: &dyn Fn(usize) -> Bounds) -> Self {
        let sort: Vec<SortKey> = order.iter().map(|key| SortKey { descending: !key.descending, nulls_first: !key.nulls_first, ..key.clone() }).collect();
        let ending = Ending { sort: &sort, first_of_each: None, offset: 0, limit: None, windows: None, outputs: &[], text: None };
        Packing::starting_at(1, &ending, values.to_vec(), Estimate(0), false, bounds).expect("the place is a key")
    }

    /// For the first ones of all groups, see [`first`](super::first). Nothing but the keys is packed. `None` if all of them are the same.
    pub fn of_first(sort: &[SortKey], bounds: &dyn Fn(usize) -> Bounds) -> Option<Self> {
        let ending = Ending { sort, first_of_each: None, offset: 0, limit: None, windows: None, outputs: &[], text: None };
        Packing::starting_at(0, &ending, vec![], Estimate(0), false, bounds)
    }

    /// The same bits for the same values, where the keys are called something else.
    pub fn with_keys(&self, sort: &[SortKey]) -> Self {
        let key = |key: &Key| {
            let expr = sort[key.position].expr.clone().ordered();
            let number = key.first_bytes.clone().map_or_else(|| expr.clone(), |function| Expr::of_text(function, expr.clone()));
            Key { expr, number, ..key.clone() }
        };
        Packing { keys: self.keys.iter().map(key).collect(), others: vec![], strings: vec![], ends: self.ends.clone(), best: None, ..*self }
    }

    /// How many of the keys have bits in the first word.
    pub fn keys_in_first_word(&self) -> usize {
        self.keys.iter().filter(|key| key.is_in_word(0)).count()
    }

    /// The first word of a row, going by only this many of the keys in it. The bits of all others are 0, so it's never larger than the whole one.
    pub fn first_word(&self, steps: &mut Steps, keys: usize, column: &mut ColumnStep) -> Value {
        let mut left = keys;
        let of = self.key_values(steps, column, |key| {
            let is_needed = left > 0 && key.is_in_word(0);
            left -= is_needed as usize;
            is_needed
        });
        pack(steps, 0, &of)
    }

    /// Skips rows in a loop over a batch if that shows that they aren't good enough.
    pub fn keep_first(&self, steps: &mut Steps, keys: usize, column: &mut ColumnStep) {
        let word = self.first_word(steps, keys, column);
        steps.push(Step::KeepBest { words: vec![word], texts: vec![] });
    }

    /// The same, but the first bits stay free.
    fn starting_at(free: usize, ending: &Ending, needed: Vec<Expr>, rows: Estimate, can_fail: bool, bounds: &dyn Fn(usize) -> Bounds) -> Option<Self> {
        let mut bits = free;
        let mut keys: Vec<Key> = vec![];
        let mut ends = vec![];
        for (position, &SortKey { ref expr, descending, nulls_first }) in ending.sort.iter().enumerate() {
            let last = |keys: &[Key], bits: usize| (bits, keys.iter().filter(|key| key.expr.ty.is_text()).count());
            ends.extend((position > 0).then(|| last(&keys, bits)));
            let expr = expr.simplified(bounds).ordered();
            // A key that comes again makes no difference, and neither does a constant string.
            if keys.iter().any(|earlier| earlier.expr == expr) || expr.ty.is_text() && matches!(expr.kind, ExprKind::Text(_) | ExprKind::Null) {
                continue;
            }
            let (first_bytes, possible) = if expr.ty.is_text() { first_bytes(&expr, &mut bits, bounds) } else { (None, expr.bounds(bounds)) };
            let number = first_bytes.clone().map_or_else(|| expr.clone(), |function| Expr::of_text(function, expr.clone()));
            let pieces = pieces(possible, descending, nulls_first, &mut bits);
            let can_fail = expr.can_fail(bounds);
            keys.push(Key { expr, position, descending, number, first_bytes, pieces, can_fail });
        }
        ends.push((bits, keys.iter().filter(|key| key.expr.ty.is_text()).count()));
        // Neither does one that's the same for all rows. But errors count for all rows if there's an order, and only
        // the statistics know that there is none.
        if keys.iter().any(|key| can_fail || key.can_fail) {
            bits = bits.max(1);
        }
        // They aren't in the order of the table anymore once some of them are replaced by others.
        let best = ending.windows.as_ref().and_then(|windows| windows.best_rows()).or_else(|| ending.best_for_text()).map(|best| {
            let position = bits.div_ceil(64);
            bits = 64 * (position + 1);
            (best, position)
        });
        let key_bits = bits;
        // Threads only look for the best rows once they have twice as many as needed. Window functions can depend on all of them.
        let keeps_best = ending.windows.is_none() && ending.limit.is_some_and(|limit| limit.saturating_add(ending.offset) < rows.0 / 2);
        let strings = keys.iter().filter(|key| key.expr.ty.is_text()).map(|key| (key.expr.clone(), 0)).collect();
        let mut packing = Packing { keys, key_bits, others: vec![], strings, words: 0, ends, keeps_best, best, text: None };
        for value in needed.into_iter().map(|value| value.simplified(bounds)) {
            if free > 0 && !packing.is_packed(&value) && is_smaller_than_inputs(&value, bounds) {
                packing.others.push((value.clone(), pieces(value.bounds(bounds), false, false, &mut bits)));
            }
            // A text can depend on such values as well, as in `CASE WHEN x::INTEGER > 1 THEN ...`.
            let mut results: Vec<Expr> = vec![];
            if free > 0 && value.ty.is_text() {
                let parts = value.find(|part| part.is_input() || !part.ty.is_text() && has_second_number(part));
                results.extend(parts.into_iter().filter(|part| !part.is_input()).cloned());
            }
            for result in &results {
                if !packing.is_packed(result) {
                    packing.others.push((result.clone(), pieces(result.bounds(bounds), false, false, &mut bits)));
                }
            }
            for number in numbers(value) {
                if packing.is_packed(&number) {
                    continue;
                }
                for input in number.find(|part| part.is_input() || results.contains(part)).into_iter().filter(|part| part.is_input()) {
                    packing.add(input, bounds, &mut bits);
                }
            }
        }
        packing.words = bits.div_ceil(64);
        // A key can have the same text, but that one has to stay as it is.
        packing.strings.extend(ending.text.map(|text| (text.clone(), 0)));
        for (_, at) in &mut packing.strings {
            *at = packing.words;
            packing.words += 2;
        }
        packing.text = ending.text.map(|_| packing.words - 2);
        if packing.words == 0 {
            // A row can't be empty.
            packing.words = 1;
        }
        (key_bits > 0 || ending.windows.is_some()).then_some(packing)
    }

    /// Whether it's exactly what the rows are sorted by, so that it doesn't have to be calculated again. Text isn't a single number.
    pub fn is_key(&self, number: &Expr) -> bool {
        !number.ty.is_text() && self.keys.iter().any(|key| key.expr == *number)
    }

    /// The same if it's something else that isn't text.
    pub fn is_packed(&self, number: &Expr) -> bool {
        !number.ty.is_text() && self.pieces(number).is_some()
    }

    /// Makes room for something that the result needs, unless it's there already.
    fn add(&mut self, input: &Expr, bounds: &dyn Fn(usize) -> Bounds, bits: &mut usize) {
        let Some(text) = text_of(input) else {
            if self.pieces(input).is_none() {
                self.others.push((input.clone(), pieces(input.bounds(bounds), false, false, bits)));
            }
            return;
        };
        if self.strings.iter().all(|(string, _)| string != text) {
            self.strings.push((text.clone(), 0));
            if text.bounds(bounds).nullable {
                self.others.push((text.clone(), vec![Packed { code: Code::Null { last: true }, start: *bits, bits: 1 }]));
                *bits += 1;
            }
        }
    }

    /// Where something is that the result needs. It can also be a key. Not for floats, because the number for the order
    /// isn't enough to get back which kind of zero or NaN it was.
    fn pieces(&self, input: &Expr) -> Option<&Pieces> {
        let key = self.keys.iter().find(|key| key.expr == *input).map(|key| &key.pieces);
        key.or_else(|| self.others.iter().find(|(other, _)| other == input).map(|(_, pieces)| pieces))
    }

    /// Which word has the first number of a string.
    fn string(&self, text: &Expr) -> usize {
        self.strings.iter().find(|(string, _)| string == text).expect("everything that the result needs is packed").1
    }

    /// The one that starts at a word.
    pub fn string_at(&self, word: usize) -> &Expr {
        &self.strings.iter().find(|(_, at)| *at == word).expect("a string starts there").0
    }

    /// How many words come before the strings.
    pub fn numbers(&self) -> usize {
        self.words - 2 * self.strings.len()
    }

    /// See [`Order::strings`](crate::Order::strings).
    pub fn strings(&self) -> Vec<usize> {
        self.strings.iter().filter(|(string, _)| string.ty.is_text() && !has_errors(string)).map(|(_, at)| *at).collect()
    }

    /// How many of the first bits and texts of a row belong to these first keys.
    pub fn end(&self, keys: usize) -> (usize, usize) {
        keys.checked_sub(1).map_or((0, 0), |last| self.ends[last])
    }

    /// See [`Order::errors`](crate::Order::errors).
    pub fn errors(&self) -> Vec<usize> {
        self.strings.iter().filter(|(string, _)| has_errors(string)).map(|(_, at)| at + 1).collect()
    }

    /// See [`Order::best_of_each`](crate::Order::best_of_each).
    pub fn best_of_each(&self) -> Option<BestOfGroups> {
        let end = |keys: usize| {
            let (bits, texts) = self.end(keys);
            KeyEnd { bits, texts }
        };
        self.best.map(|(BestRows { partition, order, rows, ties }, position)| {
            BestOfGroups { words: self.words, group: end(partition), order: end(order), texts: self.texts(), rows, ties, position, hash_mask: u64::MAX }
        })
    }

    /// See [`Order::texts`](crate::Order::texts).
    pub fn texts(&self) -> Vec<KeyText> {
        let texts = self.keys.iter().filter(|key| key.expr.ty.is_text());
        texts.map(|key| KeyText { after: key.words(), at: self.string(&key.expr), descending: key.descending }).collect()
    }

    /// See [`Order::first`](crate::Order::first).
    pub fn first_key(&self, bounds: &dyn Fn(usize) -> Bounds) -> Option<FirstKey> {
        let key = self.keys.iter().find(|key| key.pieces.iter().any(|piece| piece.bits > 0))?;
        let column = column(&key.expr)?;
        let (pieces, descending) = (key.pieces.clone(), key.descending);
        let ExprKind::OfText { function: TextFunction::Prefix(bits), .. } = key.number.kind else {
            return Some(FirstKey { column, bounds: bounds(column), pieces, text: None });
        };
        Some(FirstKey { column, bounds: key.number.bounds(bounds), pieces, text: Some(FirstText { bits, descending }) })
    }

    /// How many words have bits of keys.
    pub fn key_words(&self) -> usize {
        self.key_bits.div_ceil(64)
    }

    /// Skips rows in a loop over a batch if their first word shows that they aren't good enough.
    pub fn keep_best_early(&self, steps: &mut Steps, column: &mut ColumnStep) {
        // Other keys only matter now if they can fail, because that counts for all rows.
        let of = self.key_values(steps, column, |key| key.can_fail || key.pieces.iter().any(|piece| piece.words().contains(&0)));
        let word = pack(steps, 0, &of);
        steps.push(Step::KeepBest { words: vec![word], texts: vec![] });
    }

    /// Whether that's all of the key, so that they don't have to be checked again.
    pub fn is_checked_early(&self) -> bool {
        self.key_words() == 1 && !self.has_texts()
    }

    pub fn has_texts(&self) -> bool {
        self.keys.iter().any(|key| key.expr.ty.is_text())
    }

    /// Skips rows in a loop over single rows if any part of the key shows that they aren't good enough.
    pub fn keep_best(&self, steps: &mut Steps, column: &mut ColumnStep) {
        let of = self.key_values(steps, column, |_| true);
        let words = (0..self.key_words()).map(|word| pack(steps, word, &of)).collect();
        self.keep_best_with(steps, words, column);
    }

    fn keep_best_with(&self, steps: &mut Steps, words: Vec<Value>, column: &mut ColumnStep) {
        let texts = self.keys.iter().filter(|key| key.expr.ty.is_text());
        let texts = texts.map(|key| BestText { after: key.words(), text: string(steps, &key.expr, column), descending: key.descending }).collect();
        steps.push(Step::KeepBest { words, texts });
    }

    /// Adds the steps that append a row to those that are sorted, unless it isn't good enough.
    pub fn append(&self, steps: &mut Steps, is_checked: bool, column: &mut ColumnStep) {
        let mut of = self.key_values(steps, column, |_| true);
        let mut others = self.others.iter().peekable();
        let mut words = vec![];
        for word in 0..self.words - 2 * self.strings.len() {
            // Only gets the columns of this word, so that not all of them need a register at the same time.
            while let Some((input, pieces)) = others.next_if(|(_, pieces)| pieces[0].start / 64 == word) {
                let value = column(steps, input);
                of.extend(pieces.iter().map(|piece| (value, *piece)));
            }
            words.push(pack(steps, word, &of));
            if self.keeps_best && !is_checked && words.len() == self.key_words() {
                self.keep_best_with(steps, words.clone(), column);
            }
        }
        for (text, _) in &self.strings {
            words.extend(string(steps, text, column));
        }
        steps.push(Step::Output { cells: words });
    }

    /// Adds the steps for one of the words before the strings, for [`Self::of_best`].
    pub fn best_word(&self, steps: &mut Steps, word: usize, column: &mut ColumnStep) -> Value {
        let is_in_word = |pieces: &Pieces| pieces.iter().any(|piece| piece.bits > 0 && piece.words().contains(&word));
        let mut of = self.key_values(steps, column, |key| is_in_word(&key.pieces));
        if word == 0 {
            of.push((steps.constant(1, Type::Int64), Packed { code: Code::Distance { from: 0, descending: false, null: None }, start: 0, bits: 1 }));
        }
        for (expr, pieces) in self.others.iter().filter(|(_, pieces)| is_in_word(pieces)) {
            let value = if expr.ty.is_text() { column(steps, expr) } else { steps.expression(expr, column) };
            of.extend(pieces.iter().map(|piece| (value, *piece)));
        }
        pack(steps, word, &of)
    }

    fn key_values(&self, steps: &mut Steps, column: &mut ColumnStep, mut is_needed: impl FnMut(&Key) -> bool) -> Vec<(Value, Packed)> {
        let mut of = vec![];
        for key in self.keys.iter().filter(|key| is_needed(key)) {
            let value = steps.expression(&key.number, column);
            of.extend(key.pieces.iter().map(|piece| (value, *piece)));
        }
        of
    }

    /// Adds the steps that get something with these bounds back from the words of a row. `load` gets one of these.
    pub fn input(&self, steps: &mut Steps, load: &mut WordStep, input: &Expr, bounds: Bounds) -> Value {
        // Whether a list is null. There's no length if nothing else needs it, but the list itself.
        if let ExprKind::OfText { value, .. } = &input.kind && value.for_presence() == *input && self.pieces(input).is_none() {
            return self.input(steps, load, value, Bounds { nullable: bounds.nullable, ..Bounds::ANY });
        }
        if let Some(text) = text_of(input) {
            let field = self.string(text) + (text != input) as usize;
            let value = load(steps, field);
            let value = steps.add_bounded(Bounds { nullable: false, ..bounds }, |out| Step::Assume { out, value });
            let Some(pieces) = self.pieces(text).filter(|_| bounds.nullable) else { return value };
            let count = self.present(steps, load, pieces);
            return steps.add_bounded(bounds, |out| Step::NullIfNone { out, value, count });
        }
        let pieces = self.pieces(input).unwrap_or_else(|| unreachable!("everything that the result needs is packed, but not {input:?}"));
        let mut unpack = |steps: &mut Steps, packed: Packed, bounds| {
            let words = packed.words().map(|word| load(steps, word)).collect();
            let packed = Packed { start: packed.start % 64, ..packed };
            steps.add_bounded(bounds, |out| Step::Unpack { out, words, packed })
        };
        match pieces[..] {
            [piece] => unpack(steps, piece, bounds),
            [is_null, Packed { code: Code::Distance { from, descending, .. }, start, bits }] => {
                let count = unpack(steps, is_null, Type::Boolean.limits());
                // All of its numbers are values here.
                let packed = Packed { code: Code::Distance { from, descending, null: None }, start, bits };
                let value = unpack(steps, packed, Bounds { nullable: false, ..bounds });
                steps.add_bounded(bounds, |out| Step::NullIfNone { out, value, count })
            }
            _ => unreachable!("only null can have its own bit"),
        }
    }

    /// Whether a string isn't null, given the pieces of its first bytes, or the bit that it has instead.
    fn present(&self, steps: &mut Steps, load: &mut WordStep, pieces: &Pieces) -> Value {
        let [piece] = pieces[..] else { unreachable!("there's room for null") };
        let word = load(steps, piece.start / 64);
        let packed = Packed { start: piece.start % 64, ..piece };
        if let Code::Null { .. } = piece.code {
            return steps.add_bounded(Type::Boolean.limits(), |out| Step::Unpack { out, words: vec![word], packed });
        }
        let value = steps.add_bounded(Bounds { nullable: true, ..Bounds::ANY }, |out| Step::Unpack { out, words: vec![word], packed });
        steps.add_bounded(Type::Boolean.limits(), |out| Step::Present { out, value })
    }

    pub fn layout(&self) -> Layout {
        let fields = (0..self.words).map(|word| Field { offset: word * 8, ty: FieldType::Int64, merge: Merge::Same }).collect();
        Layout { fields, keys: 0, texts: vec![], marker: 0, size: self.words * 8 }
    }
}

impl Key {
    /// How many words there are up to the end of this key.
    fn words(&self) -> usize {
        self.pieces.last().map_or(0, |piece| (piece.start + piece.bits).div_ceil(64))
    }

    fn is_in_word(&self, word: usize) -> bool {
        self.pieces.iter().any(|piece| piece.bits > 0 && piece.words().contains(&word))
    }
}

/// The text, or the other result of a function, that this is one of the two numbers of.
fn text_of(input: &Expr) -> Option<&Expr> {
    match &input.kind {
        ExprKind::Rest(text) => Some(text),
        ExprKind::OfText { function, .. } if function.has_second_number() => Some(input),
        _ => input.ty.is_text().then_some(input),
    }
}

/// Whether a value that isn't text should be packed as it is, and not what it's calculated from: if it's calculated from several values, or from one with a second number, such as the
/// address of an error. Not if it can fail, because that only matters for rows that are left in the end. But there's no other way with an address, which can't stay.
fn is_smaller_than_inputs(value: &Expr, bounds: &dyn Fn(usize) -> Bounds) -> bool {
    !value.ty.is_text() && (has_second_number(value) || value.inputs().len() > 1 && !value.can_fail(bounds))
}

/// Whether it's calculated from something with a second number.
fn has_second_number(value: &Expr) -> bool {
    value.inputs().iter().any(|input| matches!(&input.kind, ExprKind::OfText { function, .. } if function.has_second_number()))
}

fn has_errors(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::OfText { function, .. } if function.has_errors())
}

/// Adds the steps for both numbers of a string. Null is an empty one, because whatever is in its place can have an address.
pub fn string(steps: &mut Steps, text: &Expr, column: &mut ColumnStep) -> [Value; 2] {
    [text.clone(), text.clone().rest()].map(|number| {
        let value = steps.expression(&number, column);
        if steps.bounds(value).nullable { steps.add(|out| Step::OrZero { out, value }) } else { value }
    })
}

/// The function for the first bytes of a key with text, and what's known about its result. They fill the rest of the word, together with null if there is
/// one, because the rest of the string comes before anything else that would be there. So the bounds don't depend on which
/// strings are possible.
fn first_bytes(text: &Expr, end: &mut usize, bounds: &dyn Fn(usize) -> Bounds) -> (Option<TextFunction>, Bounds) {
    if end.next_multiple_of(64) - *end < FEWEST_BITS {
        *end = end.next_multiple_of(64);
    }
    let room = 64 - *end % 64;
    let nullable = text.bounds(bounds).nullable;
    let function = TextFunction::Prefix((room - nullable as usize) as u32);
    let bounds = Bounds { nullable, ..function.bounds() };
    (Some(function), bounds)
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
