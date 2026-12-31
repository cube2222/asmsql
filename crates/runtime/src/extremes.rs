//! Answers queries from the footers of files as far as possible, see [`OverExtremes`](compiler::OverExtremes).

use crate::{Engine, MemoryColumn, MemoryTable, Result, Rows, Table, limit::QueryMemory, schedule::Cancel};
use compiler::{Bytes, ExtremeColumn, OutputColumn, OverExtremes, Pipelines, Plan, Type, Hashing};

/// The smallest and largest value of each column in a part of a table, or how many there are and a 0.
pub type Extremes = Vec<[Option<i64>; 2]>;

impl Engine {
    /// `None` if it's another kind of query, or if that's not faster.
    pub(crate) fn run_over_extremes(&self, table: &Table, plan: &Plan, hashing: Hashing, memory: &QueryMemory, cancel: &Cancel) -> Result<Option<Rows>> {
        let Table::Files(files) = table else { return Ok(None) };
        let Some(about) = files.known() else { return Ok(None) };
        let Some(over) = plan.over_extremes(&|column| about.has_extremes(column)) else { return Ok(None) };
        let (mut parts, [known, left], pieces) = about.extremes(&over.columns, &over.conditions);
        if !over.is_worth_it(known, left, self.options.enough_known, files.is_remote()) {
            return Ok(None);
        }
        let OverExtremes { plan, columns, rest, search, .. } = over;
        if left > 0 {
            let rest = Pipelines::new(&rest, hashing)?;
            parts.push(only_row(&self.run_table(&files.without(pieces.clone()).into(), &rest, None, memory, cancel)?, &columns));
        }
        let is_count = |column: &ExtremeColumn| !matches!(column, ExtremeColumn::Values(_));
        parts.push(columns.iter().map(|column| [is_count(column).then_some(0); 2]).collect());
        let column = |(number, column): (usize, &ExtremeColumn)| {
            let ty = if let ExtremeColumn::Values(number) = column { files.type_of(*number) } else { Type::Int64 };
            let values: Vec<Option<i64>> = parts.iter().flat_map(|part| part[number]).collect();
            (String::new(), MemoryColumn::nullable(ty, &values))
        };
        let mut columns: Vec<_> = columns.iter().enumerate().map(column).collect();
        if let Some(search) = search {
            let others = (0..about.table.pieces().len()).filter(|piece| !pieces.contains(piece)).collect();
            let found = self.run_table(&files.without(others).into(), &Pipelines::new(&search, hashing)?, None, memory, cancel)?;
            columns.extend(found.columns().iter().map(|column| (String::new(), only_value(&found, column, 2 * parts.len()))));
        }
        let table = MemoryTable::new(columns);
        self.run_table(&table.into(), &Pipelines::new(&plan, hashing)?, None, memory, cancel).map(Some)
    }
}

/// A column that's null in all of these rows but the first one, which has the only value of this column.
fn only_value(found: &Rows, column: &OutputColumn, rows: usize) -> MemoryColumn {
    let row = found.pieces().next().expect("a query without groups has a row");
    let is_present = column.present.is_none_or(|present| row[present] == 1);
    if column.ty.is_text() {
        let text = Bytes { first: row[column.value] as u64, rest: row[column.value + 1] as u64 };
        let first = is_present.then(|| unsafe { text.bytes() });
        return MemoryColumn::text_as(column.ty, &[&[first][..], &vec![None; rows - 1]].concat());
    }
    MemoryColumn::nullable(column.ty, &[&[is_present.then_some(row[column.value])][..], &vec![None; rows - 1]].concat())
}

/// What was found out about the parts that were read.
fn only_row(rows: &Rows, columns: &[ExtremeColumn]) -> Extremes {
    let row = rows.pieces().next().expect("a query without groups has a row");
    let mut values = rows.columns().iter().map(|column| column.present.is_none_or(|present| row[present] == 1).then(|| row[column.value]));
    let mut next = || values.next().expect("there's a column for each of them");
    columns.iter().map(|column| if let ExtremeColumn::Values(_) = column { [next(), next()] } else { [next(), Some(0)] }).collect()
}
