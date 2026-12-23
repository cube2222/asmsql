//! Results of queries.

use crate::kernels::Compiled;
use compiler::Cell;

#[derive(Debug)]
pub struct QueryResult {
    pub names: Vec<String>,
    /// In any order.
    pub rows: Rows,
    /// The kernels that had to be generated. If several queries run at once, it can include some of
    /// the others'.
    pub compiled: Compiled,
}

/// Rows as generated code writes them.
#[derive(Debug)]
pub struct Rows {
    columns: Vec<Cell>,
    /// The size of a row, in numbers.
    width: usize,
    /// Each of these has some whole rows.
    parts: Vec<Vec<i64>>,
}

impl Rows {
    pub(crate) fn new(columns: Vec<Cell>, width: usize, parts: Vec<Vec<i64>>) -> Self {
        Rows { columns, width, parts }
    }

    pub fn len(&self) -> usize {
        self.parts.iter().map(|part| part.len() / self.width).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The values of each row.
    pub fn iter(&self) -> impl Iterator<Item = impl Iterator<Item = Option<i64>>> {
        self.parts.iter().flat_map(|part| part.chunks_exact(self.width)).map(|row| {
            let is_present = |cell: &Cell| cell.present.is_none_or(|p| row[p] == 1);
            self.columns.iter().map(move |cell| is_present(cell).then_some(row[cell.value]))
        })
    }
}
