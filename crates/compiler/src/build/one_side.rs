//! Reads the rows of several tables as if they were a single one, see [`Origin::Union`](crate::Origin::Union). That's for tables of a join.
//! If there's nothing else than them, the query has [pipelines for each of them](super::sides) instead.
//!
//! Whoever scans the table only knows about its columns. In each side, these stand for something else, so there's a scan of its own that has all
//! that's needed for them:
//!
//! ```text
//! (SELECT k, v FROM a WHERE x > 5 UNION ALL SELECT y, z * 2 FROM b) AS u
//!
//! scan of u: columns k and v
//! scan of a: columns k, v and x, with a filter
//! scan of b: columns y and z, and a pipeline that calculates z * 2
//! ```

use super::{Table, filter};
use crate::{ColumnType, Expr, ExprKind, Facts, KeyRows, Scan, Side};

/// How to read one of the tables.
#[derive(Debug)]
pub struct SideScan {
    /// Its filters are only the side's own ones.
    pub scan: Scan,
    /// For each column of the other scan, where it comes from. `None` for those that are calculated from others there.
    pub columns: Vec<Option<SideColumn>>,
}

#[derive(Debug)]
pub enum SideColumn {
    /// The position of a column in the scan of the side.
    Scanned(usize),
    /// Calculated for each row, as if it was a key. Rows without one are null. If the other scan needs a function of text, that's not
    /// calculated yet, and this is about the text.
    Calculated(KeyRows, ColumnType),
}

impl SideScan {
    /// `scan` is about a table with the rows of all sides.
    pub fn new(scan: &Scan, side: &Side) -> SideScan {
        let mut table = Table::new(&side.facts, side.filter.as_ref());
        table.know_conditions(scan, side);
        let known = table.bounds.clone();
        let columns = scan.columns.iter().map(|column| {
            if column.is_calculated(&scan.columns) {
                return None;
            }
            let value = side.columns[column.number].simplified(&|number| known[number]);
            // If it's a function of another function, that one is a column as well.
            let functions = std::iter::successors(Some(column), |column| column.of.map(|of| &scan.columns[of])).filter_map(|column| column.function.clone());
            let functions: Vec<_> = functions.collect();
            if value.is_like_column() {
                let value = functions.into_iter().rev().fold(value.clone(), |value, function| Expr::of_text(function, value));
                let position = table.column(&value);
                // Functions of text can store their results with fewer bits than the type of the column has, such as `length`.
                if table.columns[position].ty == column.ty {
                    return Some(SideColumn::Scanned(position));
                }
            }
            let ty = side.columns[column.number].ty.stored();
            Some(SideColumn::Calculated(table.key_rows(&[&value], &known), ty))
        });
        let columns = columns.collect();
        SideScan { scan: Scan { can_end_early: scan.can_end_early, ..table.scan() }, columns }
    }
}

impl Side {
    /// Whether calculating one of its columns can fail. Then it's not certain that it only happens for rows that are needed.
    pub fn can_fail(&self) -> bool {
        self.columns.iter().any(|value| value.can_fail(&|number| self.facts.of(number)))
    }
}

impl Table<'_> {
    /// Takes over what a scan of all sides can skip, as far as it's about columns of this one.
    fn know_conditions(&mut self, scan: &Scan, side: &Side) {
        let all = self.all;
        let bounds = |number: usize| all.of(number);
        let compared = scan.conditions.iter().map(|condition| {
            let value = side.columns[condition.column].clone().ordered();
            Expr::compare(condition.op, value.clone(), Expr::constant(condition.constant, value.ty)).simplified(&bounds)
        });
        self.conditions.extend(filter::conditions(&compared.collect::<Vec<_>>(), &bounds));
        for condition in &scan.text_conditions {
            if let ExprKind::Column(column) = side.columns[condition.column].kind {
                self.text_conditions.push(crate::TextCondition { column, ..condition.clone() });
            }
        }
        for condition in &scan.text_key_conditions {
            if let ExprKind::Column(column) = side.columns[condition.column].kind {
                self.text_key_conditions.push(crate::TextKeyCondition { column, ..condition.clone() });
            }
        }
        for condition in &scan.null_conditions {
            if let ExprKind::Column(column) = side.columns[condition.column].kind {
                self.null_conditions.push(crate::NullCondition { column, ..*condition });
            }
        }
        for (column, filter) in &scan.about_texts {
            if let ExprKind::Column(own) = side.columns[*column].kind {
                self.about_texts.push((own, filter.map_columns(&|_| own)));
            }
        }
        for condition in &scan.key_conditions {
            if let Some(column) = filter::column(&side.columns[condition.column]) {
                self.key_conditions.push(crate::KeyCondition { column, ..condition.clone() });
            }
        }
    }
}

/// What's known about the rows of all sides together. The types are those of the first argument.
pub fn facts_of_sides(facts: &Facts, sides: &[Side]) -> Facts {
    let tables: Vec<Table> = sides.iter().map(|side| Table::known(&side.facts, side.filter.as_ref()).0).collect();
    super::sides::facts(0, facts, sides, &tables, None)
}
