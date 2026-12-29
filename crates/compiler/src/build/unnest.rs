//! Reads the values of lists as rows, see [`Origin::Unnested`](crate::Origin::Unnested). Whoever scans that only knows about its columns. This is how to read the
//! table below, whose columns are those of the rows, and then the lists.

use super::Table;
use crate::{Added, Expr, Facts, Scan, Unnested};

/// How to read the table below.
#[derive(Debug)]
pub struct UnnestScan {
    pub scan: Scan,
    /// For each column of the other scan, where it comes from. `None` for those that are calculated from others there.
    pub columns: Vec<Option<UnnestColumn>>,
    /// The lists that are needed, each with its number and its position in the scan. Or the numbers that a series is made from.
    pub lists: Vec<(usize, usize)>,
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
        let lists = needed.iter().map(|number| (*number, table.column(&Expr::column(rows + number, of.lists[*number].ty)))).collect();
        // Nothing can say how many rows are enough, because each of them can have any number of values.
        let per_row = of.facts(facts).estimated_rows.0 / facts.estimated_rows.0.max(1);
        let mut below = Scan { can_end_early: scan.can_end_early, per_row: per_row.max(1), ..table.scan() };
        let is_about_rows = |column: usize| column < rows;
        below.conditions.extend(scan.conditions.iter().filter(|condition| is_about_rows(condition.column)).cloned());
        below.text_conditions.extend(scan.text_conditions.iter().filter(|condition| is_about_rows(condition.column)).cloned());
        below.about_texts.extend(scan.about_texts.iter().filter(|(column, _)| is_about_rows(*column)).cloned());
        below.key_conditions.extend(scan.key_conditions.iter().filter(|condition| is_about_rows(condition.column)).cloned());
        below.text_key_conditions.extend(scan.text_key_conditions.iter().filter(|condition| is_about_rows(condition.column)).cloned());
        UnnestScan { scan: below, columns, lists }
    }
}
