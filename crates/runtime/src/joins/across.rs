//! What filters need of stored tables if they compare several tables. See [`JoinedColumn`].

use super::{Stored, find, table::{StoredTable, size_of_values}};
use crate::{
    Result,
    batch::{Joined, TextKernels, WorkBuffers},
    limit::{QueryMemory, Reservation},
};
use compiler::{ColumnBatch, ColumnType, JoinedColumn, JoinedValue, PipelineColumn, TextFunction};

/// The columns of stored tables for a scan.
pub struct JoinedColumns<'a> {
    pub columns: Vec<Joined>,
    /// Results of functions of text, for all rows of a table, and the strings in them.
    _results: Vec<(Vec<u8>, WorkBuffers)>,
    _reservations: Vec<Reservation<'a>>,
}

// The pointers are to columns of the stored tables, which nobody changes.
unsafe impl Sync for JoinedColumns<'_> {}
unsafe impl Send for JoinedColumns<'_> {}

impl<'a> JoinedColumns<'a> {
    pub fn new(columns: &[JoinedColumn], stored: &Stored, memory: &'a QueryMemory) -> Result<Self> {
        let (mut results, mut reservations) = (vec![], vec![]);
        let mut joined = |JoinedColumn { value, ty, .. }: &JoinedColumn| {
            let (rows, values) = match value {
                JoinedValue::Comparison(op, sides) => return Ok(Joined::Comparison(*op, *sides)),
                JoinedValue::Match { rows, table, other } => {
                    let matches = find(stored, *table).matches.iter().find(|(number, _)| number == other);
                    (rows, matches.expect("a table with columns is needed").1.all())
                }
                JoinedValue::Column { rows, table, column, functions } => {
                    let table = find(stored, *table);
                    let values = table.column(*column).all();
                    (rows, calculate(functions, table, values, memory, &mut results, &mut reservations)?)
                }
            };
            Ok(Joined::Row { rows: *rows, values, ty: *ty })
        };
        let columns = columns.iter().map(&mut joined).collect::<Result<_>>()?;
        Ok(JoinedColumns { columns, _results: results, _reservations: reservations })
    }
}

/// Applies functions to a column with text, one after the other. This way, they only run once for each row, however often that
/// matches.
fn calculate<'a>(
    functions: &[TextFunction],
    table: &StoredTable,
    mut values: ColumnBatch,
    memory: &'a QueryMemory,
    results: &mut Vec<(Vec<u8>, WorkBuffers)>,
    reservations: &mut Vec<Reservation<'a>>,
) -> Result<ColumnBatch> {
    let columns: Vec<PipelineColumn> = functions.iter().map(|function| PipelineColumn { function: Some(function.clone()), ..PipelineColumn::plain(ColumnType::Text, true) }).collect();
    let kernels = TextKernels::new(&columns, memory);
    for (i, function) in functions.iter().enumerate() {
        // The last row stands for no match, and its text is empty.
        let rows = table.rows + 1;
        let size = size_of_values(rows, function.stored());
        reservations.push(memory.reserve(size)?);
        let (mut result, mut work) = (vec![0; size], WorkBuffers::default());
        unsafe { kernels.get(i).expect("it's a function").run(values.values.cast(), rows, result.as_mut_ptr(), &mut work)? };
        values.values = result.as_ptr();
        results.push((result, work));
    }
    Ok(values)
}
