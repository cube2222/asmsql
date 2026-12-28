//! The best row that a group keeps, for [`Aggregate::Best`](crate::Aggregate::Best). It's packed like rows that are sorted, only that larger ones are better:
//!
//! ```text
//! SELECT k, arg_max(a, t), arg_max(b, t) FROM ... GROUP BY k
//!
//! word 0 = 1 << 63 | t - smallest t | first bits of the place
//! word 1 = the others | a - smallest a | b - smallest b
//! ```
//!
//! So a row is better if its numbers are larger, and a group without any has zeros. A row that isn't better only costs that comparison. Everything else is only
//! calculated for the others. Texts come after these words, see [`Merge::BestText`].

use super::{
    order::{Packing, string},
    states::{Kept, Stored},
    steps::{ColumnStep, Steps},
};
use crate::{BestRow, BestText, Bounds, Expr, ExprKind, Facts, FieldType, Merge, SortKey, Step, Type, Value};
use std::{collections::HashMap, ops::Range};

/// Which row that is, and what's needed of it.
#[derive(Clone, Debug, PartialEq)]
pub struct BestOf {
    /// See [`BestRow`].
    order: Vec<SortKey>,
    pub when: Option<Expr>,
    values: Vec<Expr>,
}

impl BestOf {
    pub fn new(best: &BestRow, facts: &Facts) -> Self {
        let when = best.when.as_ref().map(|when| when.simplified(&|number| facts.of(number)));
        BestOf { order: best.order.clone(), when: when.filter(|when| when.kind != ExprKind::Constant(1)), values: vec![best.value.clone()] }
    }

    /// Whether both are about the same row.
    pub fn is_same_row(&self, other: &BestOf) -> bool {
        (&self.order, &self.when) == (&other.order, &other.when)
    }

    /// Needs what the other one does as well.
    pub fn add(&mut self, other: BestOf) {
        for value in other.values {
            if !self.values.contains(&value) {
                self.values.push(value);
            }
        }
    }

    pub fn exprs(&self) -> Vec<&Expr> {
        self.order.iter().map(|key| &key.expr).chain(&self.when).chain(&self.values).collect()
    }

    pub fn map(&self, change: &dyn Fn(&Expr) -> Expr) -> BestOf {
        BestOf { order: self.order.iter().map(|key| key.map(change)).collect(), when: self.when.as_ref().map(change), values: self.values.iter().map(change).collect() }
    }

    pub fn packing(&self, facts: &Facts) -> Packing {
        Packing::of_best(&self.order, &self.values, &|number| facts.of(number))
    }
}

/// How a row is stored: its words, and three fields for each text.
pub fn fields(packing: &Packing) -> Vec<(FieldType, Merge)> {
    let words = (0..packing.numbers()).map(|word| if word == 0 { Merge::Best } else { Merge::OfBest });
    let texts = (packing.numbers()..packing.words).step_by(2).flat_map(|_| [Merge::BestText, Merge::OfBest, Merge::OfBest]);
    words.chain(texts).map(|merge| (FieldType::Int64, merge)).collect()
}

/// Which field has a word of a row, given the first one.
fn field_of(packing: &Packing, start: usize, word: usize) -> usize {
    start + word + word.saturating_sub(packing.numbers()) / 2
}

/// Where the numbers of a row come from.
trait Row {
    fn word(&mut self, steps: &mut Steps, word: usize) -> Value;

    /// Both numbers of the text that starts at a word, and whether there is one. If it has been copied before, that's its room.
    fn text(&mut self, steps: &mut Steps, word: usize) -> [Value; 3];
}

/// It's calculated from columns.
struct NewRow<'a, 'c> {
    packing: &'a Packing,
    column: &'a mut ColumnStep<'c>,
}

impl Row for NewRow<'_, '_> {
    fn word(&mut self, steps: &mut Steps, word: usize) -> Value {
        self.packing.best_word(steps, word, self.column)
    }

    fn text(&mut self, steps: &mut Steps, word: usize) -> [Value; 3] {
        let [first, rest] = string(steps, self.packing.string_at(word), self.column);
        [first, rest, steps.constant(1, Type::Int64)]
    }
}

/// Another group has it, in the fields from this one on.
struct RowOfGroup<'a> {
    packing: &'a Packing,
    start: usize,
}

impl Row for RowOfGroup<'_> {
    fn word(&mut self, steps: &mut Steps, word: usize) -> Value {
        let field = self.start + word;
        steps.add(|out| Step::Field { out, field })
    }

    fn text(&mut self, steps: &mut Steps, word: usize) -> [Value; 3] {
        let start = field_of(self.packing, self.start, word);
        [0, 1, 2].map(|number| steps.add(|out| Step::Field { out, field: start + number }))
    }
}

impl Kept {
    fn best_packing(&self) -> &Packing {
        self.packing.as_ref().expect("it's the best row")
    }

    /// Takes over a row if it's better than the one of the group that was found. Nothing happens if `when` is 0.
    pub fn replace_best(&self, steps: &mut Steps, when: Option<Value>, column: &mut ColumnStep) {
        self.replace(steps, when, &mut NewRow { packing: self.best_packing(), column });
    }

    /// The same for the row of another group, given its fields.
    pub fn merge_best(&self, steps: &mut Steps, fields: Range<usize>) {
        let mut row = RowOfGroup { packing: self.best_packing(), start: fields.start };
        // That's 0 if it has none.
        let first = row.word(steps, 0);
        self.replace(steps, Some(first), &mut row);
    }

    fn replace(&self, steps: &mut Steps, when: Option<Value>, row: &mut dyn Row) {
        let (packing, start) = (self.best_packing(), self.fields.start);
        let words: Vec<Value> = (0..packing.key_words()).map(|word| row.word(steps, word)).collect();
        let texts = packing.texts().into_iter().map(|key| {
            let [first, rest, _] = row.text(steps, key.at);
            (field_of(packing, start, key.at), BestText { after: key.after, text: [first, rest], descending: key.descending })
        });
        let texts = texts.collect();
        steps.push(Step::IfBetter { field: start, words: words.clone(), texts, when });
        steps.only_sometimes(|steps| {
            for word in 0..packing.numbers() {
                let value = words.get(word).copied().unwrap_or_else(|| row.word(steps, word));
                steps.push(Step::Set { field: start + word, value });
            }
            for word in (packing.numbers()..packing.words).step_by(2) {
                let value = row.text(steps, word);
                steps.push(Step::SetText { field: field_of(packing, start, word), value });
            }
        });
        steps.push(Step::EndIf);
    }

    /// All fields of a group that only has this row. They are 0 if `when` is.
    pub fn only_best(&self, steps: &mut Steps, when: Option<Value>, column: &mut ColumnStep) -> Vec<Value> {
        let packing = self.best_packing();
        let mut row = NewRow { packing, column };
        let mut values: Vec<Value> = (0..packing.numbers()).map(|word| row.word(steps, word)).collect();
        for word in (packing.numbers()..packing.words).step_by(2) {
            values.extend(row.text(steps, word));
        }
        let Some(condition) = when else { return values };
        let otherwise = steps.constant(0, Type::Int64);
        values.into_iter().map(|then| steps.add(|out| Step::Select { out, condition, then, otherwise })).collect()
    }
}

impl Stored {
    /// Both numbers of a value of the best row, or the only one twice. If it `can_be_empty`, there may be none.
    pub fn best_value(&self, steps: &mut Steps, best: &BestRow, facts: &Facts, can_be_empty: bool) -> [Value; 2] {
        let of = BestOf::new(best, facts);
        let kept = self.best(&of).expect("it's kept");
        let (packing, start) = (kept.best_packing(), kept.fields.start);
        let first = steps.add(|out| Step::Field { out, field: start });
        let known = |number: usize| facts.of(number);
        let mut words: HashMap<usize, Value> = HashMap::from([(0, first)]);
        let mut load = |steps: &mut Steps, word: usize| *words.entry(word).or_insert_with(|| steps.add(|out| Step::Field { out, field: field_of(packing, start, word) }));
        // That tells the columns of these rows apart from those of other rows.
        steps.about_input(Some(first), |steps| {
            let value = best.value.simplified(&known);
            for part in value.find(|part| packing.is_packed(part) && !part.is_input()) {
                let result = packing.input(steps, &mut load, part, part.bounds(&known));
                steps.set_known(part, result);
            }
            let numbers = if value.ty.is_text() { vec![value.clone(), value.rest()] } else { vec![value] };
            let values: Vec<Value> = numbers.iter().map(|number| {
                let mut input = |steps: &mut Steps, input: &Expr| packing.input(steps, &mut load, input, input.bounds(&known));
                let value = if packing.is_packed(number) { input(steps, number) } else { steps.expression(number, &mut input) };
                if !can_be_empty {
                    return value;
                }
                let bounds = Bounds { nullable: true, ..steps.bounds(value) };
                steps.add_bounded(bounds, |out| Step::NullIfNone { out, value, count: first })
            }).collect();
            [values[0], *values.last().expect("there is one")]
        })
    }
}
