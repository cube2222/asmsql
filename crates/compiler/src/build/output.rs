//! The last pipeline of a query, which makes the rows of the result, and the one before it if they are
//! sorted.

use super::{Ending, Query, Table, columns, numbers, filter::conjuncts, first::FirstKeys, order::Packing, sets::View, states::{Centered, Extreme, NULLS_IN_TAG, State, Stored, Sum}, steps::{ColumnStep, Remembered, Steps}, windows::NumberedRows};
use crate::{
    Aggregate, Arithmetic, BestRow, Bounds, Column, Comparison, Distances, Exact, Expr, ExprKind, Facts, FirstOfGroups, FirstOfKeys, FloatFunction, GroupTable, Input, KeyEnd, Layout, LeftOfGroup, Order, Output, OutputColumn, OverTable,
    OfPairs, Pipeline, Precision, Rank, RowsToSort, Select, SortKey, SortedGroups, Spread, Step, TextOfRows, Type, Value, Ways,
};
use std::{collections::BTreeMap, slice};

/// For queries that aren't about groups. Goes straight from batches of the table to rows.
pub fn of_rows(ending: &Ending, table: &mut Table) -> Select {
    of_some_rows(ending, None, table).0
}

/// The same for rows that also pass this condition. The filter of the table has nothing to do with it. Also returns how they are packed.
fn of_some_rows(ending: &Ending, condition: Option<&Expr>, table: &mut Table) -> (Select, Option<Packing>) {
    let passing = table.facts();
    let bounds = |number: usize| passing.of(number);
    let packing = Packing::new(ending, ending.needed(&passing), passing.estimated_rows, table.filter_can_fail(), &bounds);
    let best = packing.as_ref().filter(|packing| packing.keeps_best);
    if let Some(best) = best {
        let mut steps = Steps::default();
        best.keep_best_early(&mut steps, &mut |steps, input| table.passing_input(steps, input));
        table.add_filter(steps, Input::Batch);
        if best.has_texts() {
            // Looks at the whole key before the other columns are read, because the first bytes are often the same.
            let mut steps = Steps::default();
            best.keep_best(&mut steps, &mut |steps, input| table.passing_input(steps, input));
            table.add_filter(steps, Input::Buffer { filtered: false });
        }
    }

    let mut output = None;
    let rows = table.over_table(&Layout::default(), |table| {
        let (mut loops, is_checked) = (vec![], best.is_some_and(|best| best.is_checked_early() || best.has_texts() && table.after_filters));
        let filtered = !table.after_filters && (table.is_filtered() || best.is_some());
        if filtered {
            let mut steps = Steps::default();
            table.filter(&mut steps);
            if let Some(best) = best {
                best.keep_best_early(&mut steps, &mut |steps, input| table.passing_input(steps, input));
            }
            steps.push(Step::Buffer { hash: None });
            loops.push(steps.build(Input::Batch));
        }
        let mut steps = Steps::default();
        if let Some(condition) = condition {
            steps.keep(condition, &mut |steps, input| table.passing_input(steps, input));
        }
        output = Some(finish(&mut steps, ending, packing.as_ref(), is_checked, &mut |steps, input| table.passing_input(steps, input), &passing));
        loops.push(steps.build(Input::Buffer { filtered }));
        loops
    });
    let output = output.expect("the loops were made");
    (Select { output: Output { can_fail: rows.all.can_fail() || table.can_fail(), ..output }, rows }, packing)
}

fn ascending(expr: &Expr) -> SortKey {
    SortKey { expr: expr.clone(), descending: false, nulls_first: false }
}

/// Rows with the keys of a group and a value, which are sorted by these keys and then by others.
struct ToSort<'a> {
    keys: usize,
    sort: Vec<SortKey>,
    /// The keys, and the value if it isn't text that's ready before. For floats, that's their order. That's all that they are needed for, so rows only have to
    /// have it once.
    outputs: Vec<Expr>,
    text: Option<&'a Expr>,
    /// If only the first rows of each group are needed.
    needed: Option<usize>,
}

impl<'a> ToSort<'a> {
    /// For a value that decides about the order.
    fn by_value(keys: &[Expr], value: &Expr) -> Self {
        let outputs: Vec<Expr> = keys.iter().chain([value]).map(|expr| expr.clone().ordered()).collect();
        ToSort { keys: keys.len(), sort: outputs.iter().map(ascending).collect(), outputs, text: None, needed: None }
    }

    fn with_text(keys: &[Expr], text: &'a Expr, order: impl IntoIterator<Item = SortKey>, needed: Option<usize>) -> Self {
        let outputs: Vec<Expr> = keys.iter().map(|expr| expr.clone().ordered()).collect();
        ToSort { keys: keys.len(), sort: outputs.iter().map(ascending).chain(order).collect(), outputs, text: Some(text), needed }
    }

    fn ending(&self) -> Ending<'_> {
        let first_of_each = self.needed.map(|rows| FirstOfKeys { keys: self.keys, rows });
        Ending { sort: &self.sort, first_of_each, offset: 0, limit: None, windows: None, outputs: &self.outputs, text: self.text }
    }

    /// Which part of a row belongs to the group.
    fn group(&self, packing: Option<&Packing>) -> KeyEnd {
        let (bits, texts) = packing.map_or((0, 0), |packing| packing.end(self.keys));
        KeyEnd { bits, texts }
    }

    /// The rows that are left of each group, as a table with the keys and the value. `more` are other columns, and `width` is the size of a row with these.
    fn left(&self, facts: &Facts, output: &Output, more: Vec<(Column, OutputColumn)>, width: usize, then: impl FnOnce(&mut Table) -> Ways<OverTable>) -> GroupTable<Ways<OverTable>> {
        let column = |expr: &Expr| {
            let known = expr.bounds_in(facts);
            Column::new(expr.ty, Bounds { nullable: known.nullable && self.text != Some(expr), ..known })
        };
        let facts = Facts { columns: self.outputs.iter().chain(self.text).map(column).chain(more.iter().map(|(column, _)| *column)).collect(), ..*facts };
        let mut left = Table::new(&facts, None);
        let then = then(&mut left);
        let scan = left.scan();
        let needed = scan.reads();
        let columns = output.columns.iter().copied().chain(more.into_iter().map(|(_, column)| column)).enumerate().filter(|(number, _)| needed.contains(number)).collect();
        GroupTable { scan, columns, width, then }
    }
}

/// Finds the values with some ranks in each group, for medians and other quantiles. `then` adds the row that's left of each group to a grouping. Its columns are the
/// keys, and the numbers with these ranks.
pub fn ranks(keys: &[Expr], value: &Expr, ranks: &[Rank], is_distinct: bool, facts: &Facts, table: &mut Table, then: impl FnOnce(&mut Table) -> Ways<OverTable>) -> SortedGroups {
    let to_sort = ToSort::by_value(keys, value);
    let present = value.clone().is_present();
    let condition = Some(&present).filter(|_| value.bounds_in(facts).nullable);
    let (Select { rows, output }, packing) = of_some_rows(&to_sort.ending(), condition, table);
    // The row with the first one is there already. All others come after it.
    let first = output.columns[keys.len()];
    let value = first.value..first.value + if value.ty.is_text() { 2 } else { 1 };
    let mut width = output.width;
    let mut add = |rank: &Rank| {
        let start = width;
        width += if rank.is_value() { value.len() } else { 1 };
        // Rows without a value aren't sorted.
        let column = OutputColumn { value: start, present: None, ..first };
        let known = to_sort.outputs[keys.len()].bounds_in(facts);
        if rank.is_value() {
            (Column::new(to_sort.outputs[keys.len()].ty, Bounds { nullable: false, ..known }), column)
        } else {
            (Column::new(Type::Int64, Bounds::new(0, 1f64.to_bits() as i64)), OutputColumn { ty: Type::Int64, ..column })
        }
    };
    let more = ranks[1..].iter().map(&mut add).collect();
    let table = to_sort.left(facts, &output, more, width, then);
    let left = LeftOfGroup::Ranks { ranks: ranks.into(), is_distinct, value };
    SortedGroups { to: 0, rows: RowsToSort::OfTable(rows), output, group: to_sort.group(packing.as_ref()), left, table }
}

/// Puts the texts of all rows of a group together, for `string_agg`. See [`ranks`] for `then`.
pub fn concat(keys: &[Expr], of: &TextOfRows, facts: &Facts, table: &mut Table, then: impl FnOnce(&mut Table) -> Ways<OverTable>) -> SortedGroups {
    let mut to_sort = ToSort::with_text(keys, &of.text, of.order.iter().cloned().chain([ascending(&Expr::place())]), of.needed);
    if to_sort.ending().best_for_text().is_some() {
        // They know their place already.
        to_sort.sort.pop();
    }
    let present = of.text.clone().is_present();
    let condition = Some(&present).filter(|_| of.text.bounds_in(facts).nullable);
    let (Select { rows, output }, packing) = of_some_rows(&to_sort.ending(), condition, table);
    let packing = packing.expect("the place is a key");
    let left = LeftOfGroup::Text { at: packing.text.expect("there is one"), separator: of.separator.clone() };
    let table = to_sort.left(facts, &output, vec![], output.width, then);
    SortedGroups { to: 0, rows: RowsToSort::OfTable(rows), output, group: to_sort.group(Some(&packing)), left, table }
}

/// The same if each text only counts once. Then the rows are groups by the keys and the text, and `order` is about their columns.
pub fn concat_of_groups(from: usize, complete: Complete, of: &TextOfRows, order: Vec<SortKey>, then: impl FnOnce(&mut Table) -> Ways<OverTable>) -> SortedGroups {
    let columns: Vec<Expr> = complete.query.keys.iter().enumerate().map(|(number, key)| Expr::column(number, key.ty)).collect();
    let (text, keys) = columns.split_last().expect("the text is the last one");
    let to_sort = ToSort::with_text(keys, text, order, of.needed);
    let (rows, output, packing) = of_passing_groups(complete, &to_sort.ending());
    let packing = packing.expect("the place is a key");
    let left = LeftOfGroup::Text { at: packing.text.expect("there is one"), separator: of.separator.clone() };
    let table = to_sort.left(&complete.facts(), &output, vec![], output.width, then);
    SortedGroups { to: 0, rows: RowsToSort::OfGroups { from, rows }, output, group: to_sort.group(Some(&packing)), left, table }
}

/// Groups that are complete, and all that's known about them.
#[derive(Clone, Copy)]
pub struct Complete<'a> {
    pub query: &'a Query,
    /// About the rows that were grouped.
    pub facts: &'a Facts,
    pub stored: &'a Stored,
    /// If these are only the groups of one of several sets of keys. Whatever comes next is the same for all of them then.
    pub view: Option<&'a View>,
    /// If only the first groups are needed. All others may not be complete, so they are left out before anything can fail.
    pub first: Option<&'a FirstKeys>,
}

impl Complete<'_> {
    /// About the columns of the groups. For floats, that's about their order.
    fn bounds(&self, number: usize) -> Bounds {
        self.view.map_or_else(|| bounds(self.query, self.facts, number), |view| view.facts.of(number))
    }

    fn types(&self) -> Vec<Type> {
        let own = || self.query.keys.iter().map(|key| key.ty).chain(self.query.aggregates.iter().map(|aggregate| aggregate.ty())).collect();
        self.view.map_or_else(own, |view| view.columns.iter().map(|column| column.ty).collect())
    }

    /// Which of them pass, going by these columns.
    pub fn having(&self) -> Option<&Expr> {
        self.view.map_or(self.query.having.as_ref(), |view| view.having.as_ref())
    }

    /// What's known about the groups, by the columns of the query.
    pub fn facts(&self) -> Facts {
        self.view.map_or_else(|| facts(self.query, self.facts), |view| view.facts.clone())
    }

    /// Whether there's only one, which isn't in a hash table.
    fn is_single(&self) -> bool {
        self.query.keys.is_empty() && self.view.is_none()
    }

    fn input(&self) -> Input {
        if self.is_single() { Input::Groups } else { Input::Slots }
    }
}

/// For queries about groups, once they are complete.
pub fn of_groups(complete: Complete, ending: &Ending) -> (Pipeline, Option<Box<GroupTable<OverTable>>>, Output) {
    if ending.exprs().into_iter().chain(complete.having()).any(|expr| expr.needs_table()) {
        return through_table(complete, ending);
    }
    let (rows, output, _) = of_passing_groups(complete, ending);
    (rows, None, output)
}

/// The same if it doesn't need a table. Also returns how the rows are packed, if they are sorted.
fn of_passing_groups(complete: Complete, ending: &Ending) -> (Pipeline, Output, Option<Packing>) {
    let mut steps = Steps::default();
    let mut groups = Groups::new(&mut steps, complete);
    let facts = complete.facts();
    let bounds = |number: usize| facts.of(number);
    // A single row doesn't have to be sorted.
    let having_can_fail = complete.having().is_some_and(|having| having.can_fail(&bounds));
    let is_sorted = !complete.is_single() || ending.windows.is_some();
    let packing = if is_sorted { Packing::new(ending, ending.needed(&facts), facts.estimated_rows, having_can_fail, &bounds) } else { None };
    // Before filtering, because a sum that doesn't fit is an error for every group. If nothing is filtered, most
    // aggregates can wait until they're needed, so that not all of them need a register at the same time.
    let is_filtered = complete.having().is_some() || packing.as_ref().is_some_and(|packing| packing.keeps_best);
    let needed = columns(ending.exprs(), &bounds);
    for number in (0..complete.types().len()).filter(|number| is_filtered || !needed.contains(number)) {
        groups.column(&mut steps, number);
    }
    groups.filter(&mut steps);
    let output = finish(&mut steps, ending, packing.as_ref(), false, &mut |steps, input| groups.input(steps, input), &facts);
    let rows = Pipeline { layout: complete.stored.layout.clone(), loops: vec![steps.build(complete.input())], ..Pipeline::default() };
    let output = Output { can_fail: rows.can_fail(), ..output };
    (rows, output, packing)
}

/// The same if it needs groups as a table.
fn through_table(complete: Complete, ending: &Ending) -> (Pipeline, Option<Box<GroupTable<OverTable>>>, Output) {
    let facts = complete.facts();
    let mut table = Table::new(&facts, complete.having());
    // A single row doesn't have to be sorted.
    let sort = if complete.is_single() && ending.windows.is_none() { &[][..] } else { ending.sort };
    let Select { rows, output } = of_rows(&Ending { sort, ..*ending }, &mut table);
    let (pipeline, table) = group_table(complete, table, rows);
    let can_fail = output.can_fail || pipeline.can_fail();
    (pipeline, Some(Box::new(table)), Output { can_fail, ..output })
}

/// Makes the rows of such a table. Everything that needs its columns has to be there already.
pub fn group_table<T>(complete: Complete, table: Table, then: T) -> (Pipeline, GroupTable<T>) {
    let scan = table.scan();
    let mut steps = Steps::default();
    let mut groups = Groups::new(&mut steps, complete);
    let needed = scan.reads();
    let (mut cells, mut columns) = (vec![], vec![]);
    for (number, ty) in complete.types().into_iter().enumerate() {
        // Also those that aren't needed, because a sum that doesn't fit is an error for every group.
        let values = groups.column(&mut steps, number);
        if needed.contains(&number) {
            columns.push((number, add_cells(&mut steps, &mut cells, ty, &values[..if ty.is_text() { 2 } else { 1 }])));
        }
    }
    if cells.is_empty() {
        // Everything is constant, but there's still a row for each group.
        cells.push(steps.constant(0, Type::Int64));
    }
    let width = cells.len();
    steps.push(Step::Output { cells });
    let rows = Pipeline { layout: complete.stored.layout.clone(), loops: vec![steps.build(complete.input())], ..Pipeline::default() };
    (rows, GroupTable { scan, columns, width, then })
}

/// Adds the steps that make a row. `is_checked` says whether something before has skipped all rows that aren't good enough. The facts are about
/// the columns here.
fn finish(steps: &mut Steps, ending: &Ending, packing: Option<&Packing>, is_checked: bool, column: &mut ColumnStep, facts: &Facts) -> Output {
    let bounds = &|number: usize| facts.of(number);
    let (columns, width, order);
    if let Some(packing) = packing {
        packing.append(steps, is_checked, column);
        let mut steps = Steps::default();
        let (input, windows);
        if let Some(plan) = &ending.windows {
            let mut rows = NumberedRows::new(plan, packing, facts);
            windows = Some(rows.windows());
            rows.filter(&mut steps);
            let known = rows.all_bounds();
            (columns, width) = row(&mut steps, ending, &mut |steps, input| rows.input(steps, input), &|number| known[number], &|_| false, None);
            input = Input::Numbered;
        } else {
            let mut loaded = vec![None; packing.words];
            let mut load = |steps: &mut Steps, word: usize| *loaded[word].get_or_insert_with(|| steps.add(|out| Step::Field { out, field: word }));
            let is_there = |number: &Expr| packing.is_key(number);
            let text = packing.text.map(|at| [at, at + 1].map(|word| load(&mut steps, word)));
            (columns, width) = row(&mut steps, ending, &mut |steps, input| packing.input(steps, &mut load, input, input.bounds(bounds)), bounds, &is_there, text);
            // Moving rows around costs more than following pointers if they are large.
            input = if packing.words <= MOST_WORDS_TO_MOVE { Input::Rows } else { Input::RowPointers };
            windows = None;
        }
        let output = Pipeline { layout: packing.layout(), loops: vec![steps.build(input)], ..Pipeline::default() };
        let Packing { words, key_bits, keeps_best, .. } = *packing;
        let first_of_each = ending.first_of_each.map(|FirstOfKeys { keys, rows }| {
            let (bits, texts) = packing.end(keys);
            FirstOfGroups { bits, texts, rows }
        });
        let best_of_each = packing.best_of_each();
        order = Some(Order { first_of_each, best_of_each, words, key_bits, texts: packing.texts(), strings: packing.strings(), errors: packing.errors(), keeps_best, first: packing.first_key(bounds), windows, output });
    } else {
        (columns, width) = row(steps, ending, column, bounds, &|_| false, None);
        order = None;
    }
    Output { can_fail: false, order, offset: ending.offset, limit: ending.limit, columns, width }
}

/// The largest rows that are moved when they are sorted. For others, it's a pointer to them.
pub const MOST_WORDS_TO_MOVE: usize = 2;

/// Adds the steps that append a row to the result, and returns where each column is in it. `is_there` says whether something can be read like a
/// column, and `text` is [`Ending::text`] if there is one.
fn row(steps: &mut Steps, ending: &Ending, column: &mut ColumnStep, bounds: &dyn Fn(usize) -> Bounds, is_there: &dyn Fn(&Expr) -> bool, text: Option<[Value; 2]>) -> (Vec<OutputColumn>, usize) {
    let (mut cells, mut columns) = (vec![], vec![]);
    for expr in ending.outputs {
        let mut value = |number: &Expr| if is_there(number) { column(steps, number) } else { steps.expression(number, column) };
        let values: Vec<Value> = numbers(expr.simplified(bounds)).iter().map(&mut value).collect();
        columns.push(add_cells(steps, &mut cells, expr.ty, &values));
    }
    columns.extend(text.map(|text| add_cells(steps, &mut cells, Type::Text, &text)));
    let width = cells.len();
    steps.push(Step::Output { cells });
    (columns, width)
}

/// Adds the number of a value to a row, or both of them if it's text, and whether it's null if it can be.
pub fn add_cells(steps: &mut Steps, cells: &mut Vec<Value>, ty: Type, values: &[Value]) -> OutputColumn {
    let (first, mut present) = (cells.len(), None);
    for &value in values {
        let nullable = steps.bounds(value).nullable;
        present = nullable.then_some(value);
        cells.push(if nullable { steps.add(|out| Step::OrZero { out, value }) } else { value });
    }
    let present = present.map(|value| {
        cells.push(steps.add(|out| Step::Present { out, value }));
        cells.len() - 1
    });
    OutputColumn { ty, value: first, present }
}

/// What's known about a key or an aggregate, which are numbered in this order. As for the columns of a table, that's about
/// the order of floats.
pub fn bounds(query: &Query, facts: &Facts, number: usize) -> Bounds {
    let Some(aggregate) = number.checked_sub(query.keys.len()).map(|number| &query.aggregates[number]) else {
        return query.keys[number].clone().ordered().bounds_in(facts);
    };
    let of = |expr: &Expr, bounds: Bounds| Bounds { nullable: query.can_be_empty(expr, facts), ..bounds };
    match aggregate {
        Aggregate::CountRows | Aggregate::Count(_) => facts.count_bounds(),
        Aggregate::Sum(expr) if expr.ty.is_float() => of(expr, Bounds::ANY),
        Aggregate::Sum(expr) => {
            let (sum, bounds) = (Sum::of(expr, facts).bounds(facts), Sum::of(expr, facts).bounds(facts).within(Bounds::ANY));
            // Otherwise, it would look like a constant if all of them are too large.
            of(expr, if sum.fits(Bounds::ANY) || bounds.min < bounds.max { bounds } else { Bounds::ANY })
        }
        Aggregate::LargeSum(expr) => of(expr, Bounds::ANY),
        Aggregate::Average(expr) => of(expr, Bounds::ANY),
        // A single value isn't enough for a sample.
        Aggregate::Spread { of: expr, kind } => {
            let is_enough = matches!(kind, Spread::Variance { of_sample: false, .. }) && !query.can_be_empty(expr, facts);
            Bounds { nullable: !is_enough, ..Bounds::ANY }
        }
        // It can be a bit more than there are rows.
        Aggregate::ApproximateCount { .. } => Bounds::new(0, i64::MAX),
        Aggregate::Ranked { rank: Rank::Between(_), precision: Precision::Sketched | Precision::InFrame, .. } => Bounds { nullable: true, ..Bounds::ANY },
        Aggregate::Ranked { of: expr, precision: Precision::Sketched | Precision::InFrame, .. } => Bounds { nullable: true, ..expr.clone().ordered().bounds_in(facts) },
        Aggregate::Pairs { .. } => Bounds { nullable: true, ..Bounds::ANY },
        Aggregate::Product(expr) => of(expr, Bounds::ANY),
        Aggregate::Bits { of: expr, .. } => of(expr, bounds_of_bits(expr.bounds_in(facts))),
        Aggregate::Min(expr) | Aggregate::Max(expr) => of(expr, expr.clone().ordered().bounds_in(facts)),
        Aggregate::Concat(texts) => of(&texts.text, Bounds::ANY),
        Aggregate::Best(best) => {
            let bounds = best.value.clone().ordered().bounds_in(facts);
            Bounds { nullable: bounds.nullable || query.can_have_no_best(best, facts), ..bounds }
        }
        Aggregate::Ranked { .. } | Aggregate::OfCounts { .. } | Aggregate::Distinct(_) => unreachable!("only the first stages have them"),
    }
}

/// What numbers within these bounds can become if they are combined bit by bit.
fn bounds_of_bits(Bounds { min, max, .. }: Bounds) -> Bounds {
    // All bits before these are the same as the sign.
    let bits = [min, max].map(|number| 64 - (number ^ number >> 63).leading_zeros()).into_iter().max().expect("there are two");
    let largest = ((1u64 << bits.min(63)) - 1) as i64;
    Bounds::new(if min < 0 { -1 - largest } else { 0 }, largest)
}

/// The same for all of them, as the input of another grouping.
pub fn facts(query: &Query, facts: &Facts) -> Facts {
    let types = query.keys.iter().map(|key| key.ty).chain(query.aggregates.iter().map(Aggregate::ty));
    let columns = types.enumerate().map(|(number, ty)| Column { ty, bounds: bounds(query, facts, number) }).collect();
    // Without keys, there's a group even if there are no rows.
    if query.keys.is_empty() { Facts::exact(1, columns) } else { Facts { columns, ..*facts } }
}

/// The keys and aggregates of a group. Each one is only calculated when it's needed, and then kept.
pub struct Groups<'a> {
    of: Complete<'a>,
    /// If they are text, these are both of its numbers.
    keys: Vec<[Value; 2]>,
    aggregates: Vec<Option<Remembered<[Value; 2]>>>,
    /// The same for the columns that whatever comes next has, if these are other ones.
    viewed: Vec<Option<Remembered<[Value; 2]>>>,
}

impl<'a> Groups<'a> {
    pub fn new(steps: &mut Steps, of: Complete<'a>) -> Self {
        let viewed = (0..of.view.map_or(0, |view| view.columns.len())).map(|_| None).collect();
        let mut groups = Groups { of, keys: keys(steps, of.facts, of.stored), aggregates: of.query.aggregates.iter().map(|_| None).collect(), viewed };
        if let Some(first) = of.first {
            first.keep(steps, &mut groups);
        }
        groups
    }

    /// Only those that pass the filter. All of their aggregates are calculated, because a sum that doesn't fit is an error for
    /// every group.
    pub fn passing(steps: &mut Steps, of: Complete<'a>) -> Self {
        let mut groups = Groups::new(steps, of);
        (0..of.query.keys.len() + of.query.aggregates.len()).for_each(|number| _ = groups.own_column(steps, number));
        groups.filter(steps);
        groups
    }

    fn filter(&mut self, steps: &mut Steps) {
        let Complete { query, facts, .. } = self.of;
        let Some(having) = &query.having else { return };
        for predicate in conjuncts(having, &|number| bounds(query, facts, number)).concat() {
            steps.keep(&predicate, &mut |steps, input| of_columns(steps, input, &mut |steps, number| self.own_column(steps, number)));
        }
        if self.of.view.is_some() {
            // From here on, columns have the numbers that they have for all sets.
            steps.change_input();
        }
    }

    /// An expression over the columns.
    pub fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let known: BTreeMap<usize, Bounds> = expr.column_numbers().into_iter().map(|number| (number, self.of.bounds(number))).collect();
        steps.expression(&expr.simplified(&|number| known[&number]), &mut |steps, input| self.input(steps, input))
    }

    pub fn input(&mut self, steps: &mut Steps, input: &Expr) -> Value {
        of_columns(steps, input, &mut |steps, number| self.column(steps, number))
    }

    pub fn column(&mut self, steps: &mut Steps, number: usize) -> [Value; 2] {
        let Some(view) = self.of.view else { return self.own_column(steps, number) };
        let mut known = self.viewed[number].take();
        let values = steps.once(&mut known, |steps| {
            let column = &view.columns[number];
            let values = match column.kind {
                ExprKind::Column(own) => self.own_column(steps, own),
                ExprKind::Constant(constant) => [steps.constant(constant, column.ty); 2],
                _ => [steps.add_bounded(Bounds::NULL, |out| Step::Null { out }); 2],
            };
            // Whatever comes next has to work for the values of all sets.
            let bounds = Expr::column(number, column.ty).bounds(&|number| view.facts.of(number));
            values.map(|value| if steps.bounds(value) == bounds { value } else { steps.add_bounded(bounds, |out| Step::Assume { out, value }) })
        });
        self.viewed[number] = known;
        values
    }

    /// Of just this grouping.
    fn own_column(&mut self, steps: &mut Steps, number: usize) -> [Value; 2] {
        let Some(number) = number.checked_sub(self.keys.len()) else { return self.keys[number] };
        let Complete { query, facts, stored, .. } = self.of;
        steps.once(&mut self.aggregates[number], |steps| aggregated(steps, query, facts, stored, &query.aggregates[number]))
    }
}

/// Adds the step for a column of a group, or a function of one, given both numbers of a column.
fn of_columns(steps: &mut Steps, input: &Expr, column: &mut dyn FnMut(&mut Steps, usize) -> [Value; 2]) -> Value {
    steps.of_group(input, &mut |steps, input| match &input.kind {
        ExprKind::Rest(text) => column(steps, text.column_number())[1],
        _ => column(steps, input.column_number())[0],
    })
}

/// The values of the query's keys. All of them, because they may have to fail.
fn keys(steps: &mut Steps, facts: &Facts, stored: &Stored) -> Vec<[Value; 2]> {
    let mut nulls = 0;
    let mut values = vec![];
    for key in &stored.keys {
        let bounds = key.expr.bounds_in(facts);
        nulls += bounds.nullable as usize;
        let mut read = |field: usize| {
            let field = |out| Step::Field { out, field };
            if !bounds.nullable {
                return steps.add_bounded(bounds, field);
            }
            let value = steps.add(field);
            let (number, bit) = ((nulls - 1) / NULLS_IN_TAG, (nulls - 1) % NULLS_IN_TAG + 1);
            let tag = steps.add(|out| Step::Field { out, field: stored.tags.start + number });
            steps.add_bounded(bounds, |out| Step::Untag { out, value, tag, bit })
        };
        let first = read(key.field);
        values.push([first, if key.expr.ty.is_text() { read(key.field + 1) } else { first }]);
    }
    let known: Vec<Bounds> = stored.keys.iter().map(|key| key.expr.bounds_in(facts)).collect();
    let bounds = |number: usize| known[number];
    let mut key = |key: &Expr| {
        let mut input = |steps: &mut Steps, input: &Expr| steps.of_group(input, &mut |_, input| match &input.kind {
            ExprKind::Rest(text) => values[text.column_number()][1],
            _ => values[input.column_number()][0],
        });
        let numbers = numbers(key.simplified(&bounds));
        let first = steps.expression(&numbers[0], &mut input);
        [first, numbers.get(1).map_or(first, |rest| steps.expression(rest, &mut input))]
    };
    let keys = stored.derived.iter().map(&mut key).collect();
    steps.change_input();
    keys
}

/// What was kept of some rows, for the aggregates of these.
pub trait Kept {
    /// Adds the steps that read the numbers of a state, which must be kept.
    fn read_all(&self, steps: &mut Steps, state: &State, bounds: Bounds) -> Vec<Value>;

    /// The same for a state with a single number.
    fn read(&self, steps: &mut Steps, state: &State, bounds: Bounds) -> Value {
        let numbers = self.read_all(steps, state, bounds);
        assert_eq!(numbers.len(), 1, "{state:?}");
        numbers[0]
    }

    /// How many values a sample or a frame has, and the one with this rank.
    fn ranked(&self, _: &mut Steps, _: &Expr, _: Rank, _: Bounds) -> [Value; 2] {
        unreachable!("only totals and frames keep these")
    }

    /// Something of the best row, see [`Stored::best_value`].
    fn best_value(&self, _: &mut Steps, _: &BestRow, _: &Facts, _can_be_empty: bool) -> [Value; 2] {
        unreachable!("only groups keep these")
    }
}

/// The value of an aggregate, or both of its numbers if it's text.
pub fn aggregated(steps: &mut Steps, query: &Query, facts: &Facts, stored: &dyn Kept, aggregate: &Aggregate) -> [Value; 2] {
    if let Aggregate::Best(best) = aggregate {
        return stored.best_value(steps, best, facts, query.can_have_no_best(best, facts));
    }
    if let Aggregate::LargeSum(expr) = aggregate {
        let (low, high) = sum(steps, facts, stored, expr);
        let (low, high) = halves(steps, low, high);
        let count = query.can_be_empty(expr, facts).then(|| stored.read(steps, &State::count(expr, facts), facts.count_bounds()));
        return [false, true].map(|is_rest| {
            let value = steps.add(|out| Step::Large { out, low, high, is_rest });
            count.map_or(value, |count| steps.add_bounded(Bounds { nullable: true, ..Bounds::ANY }, |out| Step::NullIfNone { out, value, count }))
        });
    }
    let text = match aggregate {
        Aggregate::Min(value) | Aggregate::Max(value) if value.ty.is_text() => Some((value, State::ExtremeText { value: value.clone(), largest: matches!(aggregate, Aggregate::Max(_)) })),
        Aggregate::Concat(of) => Some((&of.text, State::Texts { value: of.text.clone(), separator: of.separator.clone() })),
        _ => None,
    };
    if let Some((value, state)) = text {
        let [first, rest, room] = stored.read_all(steps, &state, Bounds::ANY).try_into().expect("they have three fields");
        if !query.can_be_empty(value, facts) {
            return [first, rest];
        }
        return [first, rest].map(|value| steps.add_bounded(Bounds { nullable: true, ..Bounds::ANY }, |out| Step::NullIfNone { out, value, count: room }));
    }
    [aggregated_number(steps, query, facts, stored, aggregate); 2]
}

fn aggregated_number(steps: &mut Steps, query: &Query, facts: &Facts, stored: &dyn Kept, aggregate: &Aggregate) -> Value {
    let count = |steps: &mut Steps, expr: &Expr| stored.read(steps, &State::count(expr, facts), facts.count_bounds());
    let null_if_none = |steps: &mut Steps, value, count| {
        let bounds = Bounds { nullable: true, ..steps.bounds(value) };
        steps.add_bounded(bounds, |out| Step::NullIfNone { out, value, count })
    };
    match aggregate {
        Aggregate::CountRows => stored.read(steps, &State::Rows, facts.count_bounds()),
        Aggregate::Count(expr) => count(steps, expr),
        Aggregate::Sum(expr) | Aggregate::Average(expr) if expr.ty.is_float() => {
            let mut value = stored.read(steps, &State::FloatSum(expr.clone()), Bounds::ANY);
            let (is_average, can_be_empty) = (matches!(aggregate, Aggregate::Average(_)), query.can_be_empty(expr, facts));
            if !is_average && !can_be_empty {
                return value;
            }
            let count = count(steps, expr);
            if is_average {
                let divisor = steps.convert(count, Type::Int64, Type::Float64);
                value = steps.float_arithmetic(Arithmetic::Divide, value, divisor, Type::Float64);
            }
            if can_be_empty { null_if_none(steps, value, count) } else { value }
        }
        Aggregate::Sum(expr) => {
            let value = match sum(steps, facts, stored, expr) {
                (sum, None) => sum,
                (low, Some(high)) => steps.add(|out| Step::Whole { out, low, high }),
            };
            if !query.can_be_empty(expr, facts) {
                return value;
            }
            let count = count(steps, expr);
            null_if_none(steps, value, count)
        }
        Aggregate::Average(expr) => {
            let scale = if let Type::Decimal { scale, .. } = expr.ty { scale } else { 0 };
            let (low, high) = sum(steps, facts, stored, expr);
            let count = count(steps, expr);
            let value = steps.add(|out| Step::Average { out, low, high, count, scale });
            if query.can_be_empty(expr, facts) { null_if_none(steps, value, count) } else { value }
        }
        Aggregate::Spread { of, kind: Spread::Variance { of_sample, is_root } } => variance(steps, query, facts, stored, of, *of_sample, *is_root),
        Aggregate::Spread { of, kind } => shape(steps, facts, stored, of, *kind),
        Aggregate::ApproximateCount { of, precision: Precision::InFrame } => stored.read(steps, &State::Different(of.clone().ordered()), facts.count_bounds()),
        Aggregate::ApproximateCount { of, .. } => stored.read(steps, &State::Sketch(of.clone().ordered()), Bounds::new(0, i64::MAX)),
        Aggregate::Pairs { of, kind } => of_pairs(steps, facts, stored, of, *kind),
        Aggregate::Product(of) => {
            // See `Merge::MultiplyFloats`.
            let (stored_product, one) = (stored.read(steps, &State::Product(of.clone()), Bounds::ANY), steps.constant(1f64.to_bits() as i64, Type::Int64));
            let value = steps.add(|out| Step::Arithmetic { out, op: Arithmetic::Add, left: stored_product, right: one, check: None });
            let count = count(steps, of);
            if query.can_be_empty(of, facts) { null_if_none(steps, value, count) } else { value }
        }
        Aggregate::Bits { of, is_xor } => {
            let value = stored.read(steps, &State::Bits { value: of.clone(), is_xor: *is_xor }, bounds_of_bits(of.bounds_in(facts)));
            if !query.can_be_empty(of, facts) {
                return value;
            }
            let count = count(steps, of);
            null_if_none(steps, value, count)
        }
        Aggregate::Min(value) | Aggregate::Max(value) => {
            let expr = &value.clone().ordered();
            let (largest, bounds) = (matches!(aggregate, Aggregate::Max(_)), expr.bounds_in(facts));
            let from_order = |steps: &mut Steps, result| if value.ty.is_float() { steps.float_with_order(result, value.ty) } else { result };
            let Extreme { start, is_beyond, .. } = Extreme::new(bounds, largest);
            let distance = stored.read(steps, &State::Extreme { value: expr.clone(), largest }, Bounds::ANY);
            let start = steps.constant(start, Type::Int64);
            let op = if largest { Arithmetic::Add } else { Arithmetic::Subtract };
            let result = |out| Step::Arithmetic { out, op, left: start, right: distance, check: None };
            if !query.can_be_empty(expr, facts) {
                let result = steps.add_bounded(Bounds { nullable: false, ..bounds }, result);
                return from_order(steps, result);
            }
            let result = steps.add(result);
            let count = if is_beyond { distance } else { count(steps, expr) };
            let result = steps.add_bounded(Bounds { nullable: true, ..bounds }, |out| Step::NullIfNone { out, value: result, count });
            from_order(steps, result)
        }
        Aggregate::Ranked { of, rank, precision: Precision::Sketched | Precision::InFrame } => {
            let expr = of.clone().ordered();
            let bounds = if rank.is_value() { expr.bounds_in(facts) } else { Bounds::ANY };
            let [size, value] = stored.ranked(steps, &expr, *rank, bounds);
            let value = null_if_none(steps, value, size);
            if rank.is_value() && of.ty.is_float() { steps.float_with_order(value, of.ty) } else { value }
        }
        Aggregate::Ranked { .. } | Aggregate::OfCounts { .. } | Aggregate::Distinct(_) => unreachable!("only the first stages have them"),
        Aggregate::Concat(_) | Aggregate::Best(_) | Aggregate::LargeSum(_) => unreachable!("they can be text"),
    }
}

/// The average square of the distance from the average, or the root of that.
fn variance(steps: &mut Steps, query: &Query, facts: &Facts, stored: &dyn Kept, of: &Expr, of_sample: bool, is_root: bool) -> Value {
    let float = Type::Float64;
    let as_float = |steps: &mut Steps, number| steps.convert(number, Type::Int64, float);
    let (count, squares, mut divisor);
    if let Some(Centered { value, square }) = Centered::of(of, facts) {
        count = stored.read(steps, &State::count(of, facts), facts.count_bounds());
        let [sum, sum_of_squares] = [value, square].map(|value| sum(steps, facts, stored, &value));
        squares = steps.add(|out| Step::Spread { out, count, sum, squares: sum_of_squares });
        divisor = as_float(steps, count);
        if let Type::Decimal { scale: scale @ 1.., .. } = of.ty {
            let one = steps.constant(10f64.powi(2 * scale as i32).to_bits() as i64, float);
            divisor = steps.float_arithmetic(Arithmetic::Multiply, divisor, one, float);
        }
    } else {
        let fields = stored.read_all(steps, &State::distances(Distances::Squares, slice::from_ref(of)), Bounds::ANY);
        count = steps.add_bounded(facts.count_bounds(), |out| Step::Assume { out, value: fields[0] });
        let divisor_here = as_float(steps, count);
        // The average is this far from where the distances start.
        let average = steps.float_arithmetic(Arithmetic::Divide, fields[2], divisor_here, float);
        let product = steps.float_arithmetic(Arithmetic::Multiply, average, fields[2], float);
        let rest = steps.float_arithmetic(Arithmetic::Subtract, fields[3], product, float);
        // It can be a tiny bit below 0 because of rounding.
        squares = steps.add(|out| Step::OfFloat { out, function: FloatFunction::Abs, value: rest, ty: float.stored() });
        divisor = steps.constant(1f64.to_bits() as i64, float);
    }
    let values = if of_sample { calculate(steps, Arithmetic::Subtract, count, 1) } else { count };
    let values = as_float(steps, values);
    divisor = steps.float_arithmetic(Arithmetic::Multiply, divisor, values, float);
    let mut result = steps.float_arithmetic(Arithmetic::Divide, squares, divisor, float);
    if is_root {
        result = steps.add(|out| Step::OfFloat { out, function: FloatFunction::SquareRoot, value: result, ty: float.stored() });
    }
    if !of_sample && !query.can_be_empty(of, facts) { result } else { null_below(steps, result, &[(count, 1 + of_sample as i64)]) }
}

/// The skewness or the kurtosis, which are about the third or fourth powers of the distances from the average.
fn shape(steps: &mut Steps, facts: &Facts, stored: &dyn Kept, of: &Expr, kind: Spread) -> Value {
    let float = Type::Float64;
    let fields = stored.read_all(steps, &State::distances(Distances::Powers, slice::from_ref(of)), Bounds::ANY);
    let count = steps.add_bounded(facts.count_bounds(), |out| Step::Assume { out, value: fields[0] });
    let rows = steps.convert(count, Type::Int64, float);
    let calculate = |steps: &mut Steps, op, left, right| steps.float_arithmetic(op, left, right, float);
    let with_constant = |steps: &mut Steps, op, left, constant: f64| {
        let constant = steps.constant(constant.to_bits() as i64, float);
        calculate(steps, op, left, constant)
    };
    // `left * by - right`
    let minus = |steps: &mut Steps, left, by, right| {
        let product = with_constant(steps, Arithmetic::Multiply, left, by);
        calculate(steps, Arithmetic::Subtract, product, right)
    };
    // The first one is how far the average is from where the distances start. The others are powers of distances from there.
    let [average, squares, cubes, fourths] = [2, 3, 4, 5].map(|field| calculate(steps, Arithmetic::Divide, fields[field], rows));
    let square = calculate(steps, Arithmetic::Multiply, average, average);
    // What they are from the average instead. The variance can be a tiny bit below 0 because of rounding.
    let variance = calculate(steps, Arithmetic::Subtract, squares, square);
    let variance = steps.add(|out| Step::OfFloat { out, function: FloatFunction::Abs, value: variance, ty: float.stored() });
    let before = with_constant(steps, Arithmetic::Subtract, rows, 1.0);
    let result = if kind == Spread::Skewness {
        // `cubes - average * (3 * squares - 2 * average^2)`
        let twice = with_constant(steps, Arithmetic::Multiply, square, 2.0);
        let factor = minus(steps, squares, 3.0, twice);
        let change = calculate(steps, Arithmetic::Multiply, average, factor);
        let cubes = calculate(steps, Arithmetic::Subtract, cubes, change);
        let root = |steps: &mut Steps, value| steps.add(|out| Step::OfFloat { out, function: FloatFunction::SquareRoot, value, ty: float.stored() });
        let deviation = root(steps, variance);
        let unit = calculate(steps, Arithmetic::Multiply, variance, deviation);
        let ratio = calculate(steps, Arithmetic::Divide, cubes, unit);
        // For a sample, that's multiplied with `sqrt(n * (n - 1)) / (n - 2)`.
        let pairs = calculate(steps, Arithmetic::Multiply, rows, before);
        let pairs = root(steps, pairs);
        let others = with_constant(steps, Arithmetic::Subtract, rows, 2.0);
        let factor = calculate(steps, Arithmetic::Divide, pairs, others);
        calculate(steps, Arithmetic::Multiply, factor, ratio)
    } else {
        // `fourths - average * (4 * cubes - average * (6 * squares - 3 * average^2))`
        let thrice = with_constant(steps, Arithmetic::Multiply, square, 3.0);
        let factor = minus(steps, squares, 6.0, thrice);
        let change = calculate(steps, Arithmetic::Multiply, average, factor);
        let factor = minus(steps, cubes, 4.0, change);
        let change = calculate(steps, Arithmetic::Multiply, average, factor);
        let fourths = calculate(steps, Arithmetic::Subtract, fourths, change);
        let unit = calculate(steps, Arithmetic::Multiply, variance, variance);
        let ratio = calculate(steps, Arithmetic::Divide, fourths, unit);
        if kind == (Spread::Kurtosis { of_sample: false }) { with_constant(steps, Arithmetic::Subtract, ratio, 3.0) } else {
            // For a sample, it's `((n + 1) * ratio - 3 * (n - 1)) * (n - 1) / ((n - 2) * (n - 3))`.
            let after = with_constant(steps, Arithmetic::Add, rows, 1.0);
            let ratio = calculate(steps, Arithmetic::Multiply, after, ratio);
            let usual = with_constant(steps, Arithmetic::Multiply, before, 3.0);
            let distance = calculate(steps, Arithmetic::Subtract, ratio, usual);
            let distance = calculate(steps, Arithmetic::Multiply, distance, before);
            let others = [2.0, 3.0].map(|less| with_constant(steps, Arithmetic::Subtract, rows, less));
            let divisor = calculate(steps, Arithmetic::Multiply, others[0], others[1]);
            calculate(steps, Arithmetic::Divide, distance, divisor)
        }
    };
    null_below(steps, result, &[(count, kind.least()), (variance, SOME)])
}

/// The bits of the smallest float above 0. The others that aren't negative are in the same order as their bits.
const SOME: i64 = 1;

/// Null if one of these numbers is less than what it has to be.
fn null_below(steps: &mut Steps, value: Value, numbers: &[(Value, i64)]) -> Value {
    let conditions: Vec<Value> = numbers.iter().map(|&(number, least)| {
        let least = steps.constant(least, Type::Int64);
        steps.compare(Comparison::Ge, number, least)
    }).collect();
    let all = conditions.into_iter().reduce(|left, right| steps.add_bounded(Type::Boolean.limits(), |out| Step::And { out, left, right })).expect("there is one");
    steps.add_bounded(Bounds { nullable: true, ..Bounds::ANY }, |out| Step::NullIfNone { out, value, count: all })
}

/// Something about how two values change together, given the fields of a [`Merge::Spread`](crate::Merge::Spread) of `x` and `y`.
fn of_pairs(steps: &mut Steps, facts: &Facts, stored: &dyn Kept, of: &[Expr; 2], kind: OfPairs) -> Value {
    let float = Type::Float64;
    let fields = stored.read_all(steps, &State::distances(Distances::Pairs, &of[..]), Bounds::ANY);
    let count = steps.add_bounded(facts.count_bounds(), |out| Step::Assume { out, value: fields[0] });
    let rows = steps.convert(count, Type::Int64, float);
    let calculate = |steps: &mut Steps, op, left, right| steps.float_arithmetic(op, left, right, float);
    // How far the averages are from where the distances start.
    let averages = [0, 1].map(|value| calculate(steps, Arithmetic::Divide, fields[3 + value], rows));
    // The sum of the products of the distances from the averages.
    let products = |steps: &mut Steps, number: usize| {
        let (a, b) = Distances::Pairs.products()[number];
        let moved = calculate(steps, Arithmetic::Multiply, averages[a], fields[3 + b]);
        let sum = calculate(steps, Arithmetic::Subtract, fields[5 + number], moved);
        // A sum of squares can be a tiny bit below 0 because of rounding.
        if a == b { steps.add(|out| Step::OfFloat { out, function: FloatFunction::Abs, value: sum, ty: float.stored() }) } else { sum }
    };
    // How many pairs there have to be, and which sums have to be more than 0.
    let mut needed = vec![(count, 1)];
    let result = match kind {
        OfPairs::Products(number) => products(steps, number),
        OfPairs::Covariance { of_sample } => {
            let sum = products(steps, 1);
            needed[0].1 += of_sample as i64;
            let divisor = if of_sample { self::calculate(steps, Arithmetic::Subtract, count, 1) } else { count };
            let divisor = steps.convert(divisor, Type::Int64, float);
            calculate(steps, Arithmetic::Divide, sum, divisor)
        }
        OfPairs::Correlation => {
            let [xx, xy, yy] = [0, 1, 2].map(|number| products(steps, number));
            needed.extend([(xx, SOME), (yy, SOME)]);
            let square = calculate(steps, Arithmetic::Multiply, xx, yy);
            let root = steps.add(|out| Step::OfFloat { out, function: FloatFunction::SquareRoot, value: square, ty: float.stored() });
            calculate(steps, Arithmetic::Divide, xy, root)
        }
        OfPairs::Slope | OfPairs::Intercept => {
            let [xx, xy] = [0, 1].map(|number| products(steps, number));
            needed.push((xx, SOME));
            let slope = calculate(steps, Arithmetic::Divide, xy, xx);
            if kind == OfPairs::Slope { slope } else {
                let [x, y] = [0, 1].map(|value| calculate(steps, Arithmetic::Add, fields[1 + value], averages[value]));
                let moved = calculate(steps, Arithmetic::Multiply, slope, x);
                calculate(steps, Arithmetic::Subtract, y, moved)
            }
        }
        OfPairs::Determination => {
            let [xx, xy, yy] = [0, 1, 2].map(|number| products(steps, number));
            needed.push((xx, SOME));
            // If `y` is always the same, the line goes through all of them.
            let (one, zero) = (steps.constant(1f64.to_bits() as i64, float), steps.constant(0, Type::Int64));
            let is_line = steps.compare(Comparison::Eq, yy, zero);
            let [explained, all] = [(xy, xy), (xx, yy)].map(|(left, right)| calculate(steps, Arithmetic::Multiply, left, right));
            let part = calculate(steps, Arithmetic::Divide, explained, all);
            steps.add(|out| Step::Select { out, condition: is_line, then: one, otherwise: part })
        }
    };
    null_below(steps, result, &needed)
}

/// The sum of an expression. If that may not fit in 64 bits, it has two halves, as in `Step::Whole`.
fn sum(steps: &mut Steps, facts: &Facts, stored: &dyn Kept, expr: &Expr) -> (Value, Option<Value>) {
    let sum = Sum::of(expr, facts);
    let Sum { factor, offset, .. } = sum;
    let (low, high) = match sum.state(facts) {
        None => (steps.constant(0, Type::Int64), None),
        Some(state @ State::Halves(_)) => {
            let halves = stored.read_all(steps, &state, Bounds::ANY);
            (halves[0], Some(halves[1]))
        }
        Some(state) => (stored.read(steps, &state, sum.value.sum_in(facts).within(Bounds::ANY)), None),
    };
    if offset == 0 {
        return (if factor == 1 { low } else { calculate(steps, Arithmetic::Multiply, low, factor) }, high);
    }
    let count = stored.read(steps, &State::count(expr, facts), facts.count_bounds());
    if high.is_none() && sum.fits(facts) {
        let product = if factor == 1 { low } else { calculate(steps, Arithmetic::Multiply, low, factor) };
        let offsets = calculate(steps, Arithmetic::Multiply, count, offset as i64);
        return (add(steps, product, offsets), None);
    }
    let (low, high) = halves(steps, low, high);
    // There are less than 2^31 rows, so both parts of the product fit, and so do the sums.
    let more_low = calculate(steps, Arithmetic::Multiply, count, (offset & u32::MAX as i128) as i64);
    let more_high = calculate(steps, Arithmetic::Multiply, count, (offset >> 32) as i64);
    (add(steps, low, more_low), Some(add(steps, high, more_high)))
}

/// Of a sum that may be a single number.
fn halves(steps: &mut Steps, low: Value, high: Option<Value>) -> (Value, Value) {
    match high {
        Some(high) => (low, high),
        None => (steps.add(|out| Step::Low { out, value: low }), steps.add(|out| Step::High { out, value: low })),
    }
}

fn calculate(steps: &mut Steps, op: Arithmetic, left: Value, constant: i64) -> Value {
    let right = steps.constant(constant, Type::Int64);
    unchecked(steps, op, left, right)
}

fn add(steps: &mut Steps, left: Value, right: Value) -> Value {
    unchecked(steps, Arithmetic::Add, left, right)
}

/// For numbers that fit, or that aren't supposed to have a sign.
fn unchecked(steps: &mut Steps, op: Arithmetic, left: Value, right: Value) -> Value {
    let exact: Exact = op.range(steps.bounds(left), steps.bounds(right));
    let bounds = if exact.fits(Bounds::ANY) { exact.within(Bounds::ANY) } else { Bounds::ANY };
    steps.add_bounded(bounds, |out| Step::Arithmetic { out, op, left, right, check: None })
}

impl Stored {
    /// Where the number of values is, and the one with this rank.
    pub fn ranked_fields(&self, of: &Expr, rank: Rank) -> Option<[usize; 2]> {
        self.states.iter().find_map(|kept| match &kept.state {
            State::Sample { of: other, ranks } if other == of => ranks.iter().position(|other| *other == rank).map(|position| [kept.fields.start, kept.fields.start + 1 + position]),
            _ => None,
        })
    }
}

impl Kept for Stored {
    fn read_all(&self, steps: &mut Steps, state: &State, bounds: Bounds) -> Vec<Value> {
        let fields = self.fields(state).unwrap_or_else(|| unreachable!("{state:?} is kept"));
        fields.map(|field| steps.add_bounded(bounds, |out| Step::Field { out, field })).collect()
    }

    fn ranked(&self, steps: &mut Steps, of: &Expr, rank: Rank, bounds: Bounds) -> [Value; 2] {
        let [size, value] = self.ranked_fields(of, rank).expect("it's kept");
        [(size, Bounds::new(0, i64::MAX)), (value, Bounds { nullable: false, ..bounds })].map(|(field, bounds)| steps.add_bounded(bounds, |out| Step::Field { out, field }))
    }

    fn best_value(&self, steps: &mut Steps, best: &BestRow, facts: &Facts, can_be_empty: bool) -> [Value; 2] {
        Stored::best_value(self, steps, best, facts, can_be_empty)
    }
}
