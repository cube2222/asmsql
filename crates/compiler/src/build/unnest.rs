//! Reads the values of lists as rows, see [`Origin::Unnested`](crate::Origin::Unnested). Whoever scans that only knows about its columns. This is how to read the
//! table below, whose columns are those of the rows, and then the lists.

use super::{Table, needed_by};
use crate::{Added, Expr, Facts, JsonFunction, PipelineColumn, Scan, TextFunction, Type, Unnested, json_values::{Form, Step, items::JsonItems}};

/// How to read the table below.
#[derive(Debug)]
pub struct UnnestScan {
    pub scan: Scan,
    /// For each column of the other scan, where it comes from. `None` for those that are calculated from others there.
    pub columns: Vec<Option<UnnestColumn>>,
    /// The lists that are needed, each with its number and its position in the scan. Or the numbers that a series is made from.
    pub lists: Vec<(usize, usize)>,
    /// If they aren't needed, because the values are read right from arrays in JSON.
    pub json: Option<JsonRows>,
}

/// How to do that.
#[derive(Debug)]
pub struct JsonRows {
    /// The position of the arrays in the scan below.
    pub column: usize,
    /// Whether it's an error if something isn't an array.
    pub fails: bool,
    /// Several ways, of which the first one does as little as possible, and the last one everything at once.
    pub ways: Vec<JsonWay>,
}

#[derive(Debug)]
pub struct JsonWay {
    pub items: JsonItems,
    /// For each column of the other scan that's a function of the value, or of several ones: the number of the first of these among those that are calculated together with the
    /// value. All others are calculated from the value later.
    pub made: Vec<Option<usize>>,
}

impl JsonRows {
    /// The ways to read the values for a scan. `item` is the number of the column that they are.
    fn ways(scan: &Scan, item: usize, keys: &[Step], form: Form) -> Vec<JsonWay> {
        let none = || vec![None; scan.columns.len()];
        if form != Form::Json || !keys.is_empty() {
            return vec![JsonWay { items: JsonItems::Found { keys: keys.into(), form }, made: none() }];
        }
        // The functions that need the value itself, and whether something else does.
        let (mut functions, mut others): (Vec<(usize, &[JsonFunction])>, bool) = (vec![], false);
        let of_value = |column: &PipelineColumn| !column.is_calculated(&scan.columns) && column.number == item && column.of.is_none();
        for (number, column) in scan.columns.iter().enumerate().filter(|(_, column)| of_value(column)) {
            let all: &[JsonFunction] = match &column.function {
                Some(TextFunction::Json(function)) => std::slice::from_ref(function),
                Some(TextFunction::JsonRecord(record)) => &record.functions,
                _ => &[],
            };
            let starts_with_key = |function: &JsonFunction| matches!(function.path.first(), Some(Step::Key(_))) && !function.is_alone();
            if !all.is_empty() && all.iter().all(starts_with_key) { functions.push((number, all)) } else { others = true }
        }
        let way = |is_first: &dyn Fn(usize) -> bool| {
            let (mut made, mut together) = (none(), vec![]);
            let (now, later): (Vec<_>, Vec<_>) = functions.iter().partition(|(number, _)| is_first(*number));
            for (number, all) in now {
                made[number] = Some(together.len());
                together.extend(all.iter().cloned());
            }
            (together.len() <= JsonItems::MOST).then(|| JsonWay { items: JsonItems::All { with_items: others || !later.is_empty(), functions: together.into() }, made })
        };
        // What the first filter doesn't need may only be needed of a few values later.
        let of_filters = needed_by(scan.filters.iter(), &scan.columns);
        let first = of_filters.first().and_then(|needed| way(&|number| needed.contains(&number)));
        let mut ways: Vec<JsonWay> = first.into_iter().chain(way(&|_| true)).collect();
        ways.dedup_by(|a, b| a.items == b.items);
        if ways.is_empty() { vec![JsonWay { items: JsonItems::All { functions: [].into(), with_items: true }, made: none() }] } else { ways }
    }
}

#[derive(Debug, PartialEq)]
pub enum UnnestColumn {
    /// The position of a column in the scan below. Functions of text are calculated there, only once for each row.
    Row(usize),
    /// A value of one of the lists, by its place among those that are needed.
    Item(usize),
    /// The number of the value in its list, counted from 1.
    Place,
}

impl UnnestScan {
    pub fn new(scan: &Scan, of: &Unnested, facts: &Facts) -> UnnestScan {
        let mut table = Table::new(facts, None);
        let rows = of.side.columns.len();
        let is_of_lists = of.added == Added::Lists;
        let items = if is_of_lists { of.lists.len() } else { 1 };
        let read = |list: usize| scan.columns.iter().any(|column| !column.is_calculated(&scan.columns) && column.number == rows + list);
        let needed: Vec<usize> = if is_of_lists { of.needed_lists(read) } else { (0..of.added.needed(of.lists.len())).collect() };
        let columns = scan.columns.iter().map(|column| {
            if column.is_calculated(&scan.columns) {
                return None;
            }
            Some(match column.number.checked_sub(rows) {
                None => {
                    // If it's a function of another function, that one is a column as well.
                    let functions = std::iter::successors(Some(column), |column| column.of.map(|of| &scan.columns[of])).filter_map(|column| column.function.clone());
                    let functions: Vec<_> = functions.collect();
                    let value = Expr::column(column.number, facts.columns[column.number].ty);
                    UnnestColumn::Row(table.column(&functions.into_iter().rev().fold(value, |value, function| Expr::of_text(function, value))))
                }
                Some(number) if number < items && is_of_lists => UnnestColumn::Item(needed.iter().position(|list| *list == number).expect("it's needed")),
                Some(number) if number < items => UnnestColumn::Item(number),
                Some(_) => UnnestColumn::Place,
            })
        });
        let columns = columns.collect();
        let json = of.json().map(|array| JsonRows {
            column: table.column(&Expr::column(rows + of.lists.len(), Type::Json)),
            fails: array.fails,
            ways: JsonRows::ways(scan, rows, &array.keys, array.form),
        });
        // Then nobody needs the list.
        let needed = if json.is_some() { vec![] } else { needed };
        let lists = needed.iter().map(|number| (*number, table.column(&Expr::column(rows + number, of.lists[*number].ty)))).collect();
        // Nothing can say how many rows are enough, because each of them can have any number of values.
        let per_row = of.facts(facts).estimated_rows.0 / facts.estimated_rows.0.max(1);
        let mut below = Scan { can_end_early: scan.can_end_early, per_row: per_row.max(1), ..table.scan() };
        let is_about_rows = |column: usize| column < rows;
        below.conditions.extend(scan.conditions.iter().filter(|condition| is_about_rows(condition.column)).cloned());
        below.text_conditions.extend(scan.text_conditions.iter().filter(|condition| is_about_rows(condition.column)).cloned());
        below.about_texts.extend(scan.about_texts.iter().filter(|(column, _)| is_about_rows(*column)).cloned());
        below.key_conditions.extend(scan.key_conditions.iter().filter(|condition| is_about_rows(condition.column)).cloned());
        below.null_conditions.extend(scan.null_conditions.iter().filter(|condition| is_about_rows(condition.column)));
        below.text_key_conditions.extend(scan.text_key_conditions.iter().filter(|condition| is_about_rows(condition.column)).cloned());
        UnnestScan { scan: below, columns, lists, json }
    }
}
