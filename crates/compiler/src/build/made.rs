//! Columns that are made from several others: text that's put together, and functions of several values, such as `repeat(s, n)`.
//!
//! They are calculated like columns that are read, once for each row that is left when something needs them. So functions of them, comparisons and
//! sorting work as for any other column, and none of them has to know how it's made.

use super::{Table, numbers, steps::Steps};
use crate::{
    Bounds, Column, Each, EachValue, Estimate, Expr, ExprKind, Facts, Input, ListItem, Made, MadeOf, Nulls, NumberForm, Pipeline, PipelineColumn, Reduce, ReduceList, RowFunction, RowValue, Step, TextPart, Type, Value,
    has_only_digits, lists::{ListRow, values_of}, print::longest,
};
use std::sync::Arc;

impl Table<'_> {
    /// The position of a column with it.
    pub fn made(&mut self, expr: &Expr) -> usize {
        if let Some(position) = self.columns.iter().position(|column| column.made.as_ref().is_some_and(|made| made.expr == *expr)) {
            return position;
        }
        // Nothing says which filters have run before.
        let known = self.all.all_bounds();
        let known = |number: usize| known[number];
        let mut steps = Steps::default();
        let how = match &expr.kind {
            ExprKind::Concat(parts) => self.put_together(&mut steps, parts, &known),
            ExprKind::OfRow { function, values } => {
                self.values_of(&mut steps, function.nulls(), values, &known);
                MadeOf::Function(*function)
            }
            ExprKind::EachValue { list, others, each } => {
                let (others, width) = self.lists_with_others(&mut steps, list, others, &known);
                MadeOf::Values(Box::new(EachValue::new(values_of(list.ty).expect("it's a list"), others, width, each)))
            }
            ExprKind::Reduced { list, others, reduce } => {
                let (others, width) = self.lists_with_others(&mut steps, list, others, &known);
                MadeOf::Reduced(Box::new(ReduceList::new(values_of(list.ty).expect("it's a list"), others, width, reduce)))
            }
            _ => unreachable!("{expr:?} isn't made from several columns"),
        };
        let pipeline = Pipeline { columns: self.columns.clone(), loops: vec![steps.build(Input::Buffer { filtered: false })], ..Pipeline::default() };
        // Even without any columns, a calculation can fail, so that it isn't a constant.
        let number = expr.column_numbers().first().copied().unwrap_or(0);
        let nullable = expr.bounds(&known).nullable;
        let item = self.item(expr, &known);
        let made = Some(Arc::new(Made { expr: expr.clone(), pipeline, how, item }));
        self.columns.push(PipelineColumn { number, function: None, of: None, comparison: None, made, codes_of: None, ty: expr.ty.stored(), nullable });
        self.columns.len() - 1
    }

    /// See [`Made::item`].
    fn item(&mut self, expr: &Expr, known: &dyn Fn(usize) -> Bounds) -> Option<ListItem> {
        let ExprKind::OfRow { function: RowFunction::List { kind: kind @ (ListRow::Get | ListRow::Has), .. }, values } = &expr.kind else { return None };
        let [list, place] = &values[..] else { unreachable!("it's about a list and a place") };
        let ExprKind::Column(_) = list.kind else { return None };
        let list = self.column(list);
        let mut steps = Steps::default();
        self.values_of(&mut steps, Nulls::Result, std::slice::from_ref(place), known);
        let places = Pipeline { columns: self.columns.clone(), loops: vec![steps.build(Input::Buffer { filtered: false })], ..Pipeline::default() };
        (!places.can_fail()).then(|| ListItem { list, place: place.clone(), places, is_has: *kind == ListRow::Has })
    }

    /// Adds the steps for the numbers that a value is stored as.
    fn numbers_of(&mut self, steps: &mut Steps, value: &Expr, known: &dyn Fn(usize) -> Bounds) -> Vec<Value> {
        numbers(value.clone()).iter().map(|number| steps.expression(number, &mut |steps, input| self.input(steps, input, input.bounds(known)))).collect()
    }

    /// Adds the steps for a list, and for other values that are needed for each value of it. Returns where these are, with their types, and how many numbers a row has.
    fn lists_with_others(&mut self, steps: &mut Steps, list: &Expr, others: &[Expr], known: &dyn Fn(usize) -> Bounds) -> (Vec<(Type, RowValue)>, usize) {
        let (mut cells, mut is_there) = (vec![], None);
        let (mut places, mut present) = (vec![], vec![]);
        for (number, value) in [list].into_iter().chain(others).enumerate() {
            let value = value.simplified(known);
            let (at, numbers) = (cells.len(), self.numbers_of(steps, &value, known));
            let nullable = numbers.iter().find(|number| steps.bounds(**number).nullable).copied();
            let flag = nullable.map(|value| steps.boolean(&[], |out| Step::Present { out, value }));
            cells.extend(numbers.into_iter().map(|value| if nullable.is_some() { steps.add(|out| Step::OrZero { out, value }) } else { value }));
            if number == 0 {
                is_there = flag;
                continue;
            }
            places.push((value.ty, RowValue { ty: value.ty.stored(), at, present: flag.map(|_| present.len()) }));
            present.extend(flag);
        }
        // They come after all values.
        places.iter_mut().for_each(|(_, place)| place.present = place.present.map(|number| cells.len() + number));
        cells.extend(present);
        let width = cells.len();
        steps.push(Step::Output { cells });
        if let Some(is_there) = is_there {
            steps.push(Step::Valid(is_there));
        }
        (places, width)
    }

    fn put_together(&mut self, steps: &mut Steps, parts: &[Expr], known: &dyn Fn(usize) -> Bounds) -> MadeOf {
        let (mut made, mut bytes, mut texts) = (vec![], 0, vec![]);
        for part in parts {
            let part = part.simplified(known);
            if let ExprKind::Text(text) = &part.kind {
                bytes += text.bytes().len();
                made.push(TextPart::Constant(text.clone()));
                continue;
            }
            if let ExprKind::InForm { value, form } = &part.kind {
                let value = self.numbers_of(steps, value, known)[0];
                bytes += match form {
                    NumberForm::Padded(digits) if has_only_digits(steps.bounds(value), *digits) => *digits as usize,
                    // At most 16 digits and a sign.
                    NumberForm::Padded(_) => 17,
                    NumberForm::Bits(each) => 64 / *each as usize,
                    NumberForm::Character => char::MAX.len_utf8(),
                };
                made.push(TextPart::InForm { value, form: *form });
                continue;
            }
            let number = optional_number(&part, known);
            let values = self.numbers_of(steps, number.unwrap_or(&part), known);
            if let Some(number) = number.or((!part.ty.is_text()).then_some(&part)) {
                bytes += longest(number.ty);
                made.push(TextPart::Number { value: values[0], ty: number.ty, optional: *number != part });
                continue;
            }
            let (mut longest, mut columns) = (0, vec![]);
            for text in alternatives(&part) {
                match &text.kind {
                    ExprKind::Text(text) => longest = longest.max(text.bytes().len()),
                    ExprKind::Null => {}
                    _ => columns.push(self.column(text)),
                }
            }
            columns.sort();
            columns.dedup();
            texts.extend((!columns.is_empty()).then_some(columns));
            bytes += longest;
            made.push(TextPart::Text([values[0], values[1]]));
        }
        steps.push(Step::Concat { parts: made });
        MadeOf::Parts { bytes, texts }
    }

    /// Everything that a function needs of a row. Null becomes 0, or an empty text.
    fn values_of(&mut self, steps: &mut Steps, nulls: Nulls, values: &[Expr], known: &dyn Fn(usize) -> Bounds) {
        let (mut cells, mut present) = (vec![], vec![]);
        for value in values {
            let numbers = self.numbers_of(steps, &value.simplified(known), known);
            let nullable = numbers.iter().find(|number| steps.bounds(**number).nullable).copied();
            present.push(nullable.map(|value| steps.boolean(&[], |out| Step::Present { out, value })));
            cells.extend(numbers.into_iter().map(|value| if nullable.is_some() { steps.add(|out| Step::OrZero { out, value }) } else { value }));
        }
        if nulls != Nulls::Result {
            let present: Vec<Value> = present.iter().map(|present| present.unwrap_or_else(|| steps.constant(1, Type::Int64))).collect();
            cells.extend(present);
        }
        steps.push(Step::Output { cells });
        let is_there = match nulls {
            Nulls::Result => present.into_iter().flatten().reduce(|left, right| steps.boolean(&[], |out| Step::And { out, left, right })),
            Nulls::Ignored => {
                let all: Option<Vec<Value>> = present.into_iter().collect();
                all.and_then(|all| all.into_iter().reduce(|left, right| steps.boolean(&[], |out| Step::Or { out, left, right })))
            }
            Nulls::Kept => None,
        };
        if let Some(is_there) = is_there {
            steps.push(Step::Valid(is_there));
        }
    }
}

/// The columns of a table that only exists while a list is looked at: these, and then values of its row.
fn facts_of(own: Vec<Column>, others: &[(Type, RowValue)]) -> Facts {
    let others = others.iter().map(|(ty, other)| Column::any(*ty, other.present.is_some()));
    Facts { most_rows: usize::MAX, estimated_rows: Estimate(usize::MAX), columns: own.into_iter().chain(others).collect() }
}

/// The place of a value.
fn place() -> Column {
    Column::new(Type::Int64, Bounds::new(1, i32::MAX as i64))
}

impl Table<'_> {
    /// The pipeline that returns a value, and which rows have one.
    fn only_value(&mut self, value: &Expr) -> Pipeline {
        let (known, mut steps) = (self.bounds.clone(), Steps::default());
        self.values_of(&mut steps, Nulls::Result, &[value.simplified(&|number| known[number])], &|number| known[number]);
        Pipeline { columns: self.columns.clone(), loops: vec![steps.build(Input::Buffer { filtered: false })], ..Pipeline::default() }
    }
}

fn without_types(others: Vec<(Type, RowValue)>) -> Vec<RowValue> {
    others.into_iter().map(|(_, other)| other).collect()
}

impl EachValue {
    fn new(from: Type, others: Vec<(Type, RowValue)>, width: usize, each: &Each) -> EachValue {
        let facts = facts_of(vec![Column::any(from, true), place()], &others);
        let mut table = Table::new(&facts, each.filter.as_ref());
        // A list has only one kind of zero and of NaN.
        let value = if each.value.ty.is_float() { each.value.clone().float_order().from_float_order(each.value.ty) } else { each.value.clone() };
        let values = table.only_value(&value);
        let lists = others.iter().map(|(ty, _)| values_of(*ty)).collect();
        EachValue { from, to: value.ty, width, others: without_types(others), lists, scan: table.scan(), values }
    }
}

impl ReduceList {
    fn new(from: Type, others: Vec<(Type, RowValue)>, width: usize, reduce: &Reduce) -> ReduceList {
        let to = reduce.next.ty;
        let facts = facts_of(vec![Column::any(to, true), Column::any(from, true), place()], &others);
        let mut table = Table::new(&facts, None);
        let values = table.only_value(&reduce.next);
        let others = without_types(others);
        ReduceList { from, to, width, start: reduce.start.map(|start| others[start]), others, scan: table.scan(), values }
    }
}

/// If it's a number as text, or an empty string where that's null, the number. There's no need to make a text of its own for that.
fn optional_number<'a>(part: &'a Expr, known: &dyn Fn(usize) -> Bounds) -> Option<&'a Expr> {
    let ExprKind::Case { condition, then, otherwise } = &part.kind else { return None };
    let (ExprKind::Not(is_null), ExprKind::Concat(parts), ExprKind::Text(empty)) = (&condition.kind, &then.kind, &otherwise.kind) else { return None };
    let [number] = &parts[..] else { return None };
    (empty.bytes().is_empty() && **is_null == number.clone().is_null().simplified(known)).then_some(number)
}

/// The texts of which this is one.
fn alternatives(text: &Expr) -> Vec<&Expr> {
    match &text.kind {
        ExprKind::Case { then, otherwise, .. } => [alternatives(then), alternatives(otherwise)].concat(),
        ExprKind::Parsed { value, .. } => alternatives(value),
        _ => vec![text],
    }
}
