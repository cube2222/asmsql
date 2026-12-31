//! Between the readers of files and queries. A reader only has [the columns of its file](ReadBatch). This makes of them what a query wants: [functions of texts](crate::outputs), the
//! [columns that come from the name of the file](crate::file_columns), and only the rows that are needed, if it's [known](crate::chosen) which ones that is.

use crate::{
    Result,
    batch::{Columns, TextKernels, stored_columns},
    chosen::OfMorsel,
    file_columns::{FileColumns, OfFile},
    limit::ReadMemory,
    outputs::{Outputs, OutputsBuffers, outputs_of},
    sink::Sink,
};
use compiler::ColumnBatch;
use extension::{ListValues, ReadBatch, Texts, Values};
use std::ops::Range;

/// What a reader passes its batches on to.
pub struct FromFile<'a, 's> {
    of_file: OfFile<'a>,
    chosen: Option<OfMorsel<'a>>,
    columns: Vec<StoredColumn<'a>>,
    /// Which of these each column of the query is made of, and which of its outputs it is. Nothing asks for the others, because they aren't in the file, or are calculated from others.
    places: Vec<Option<(usize, usize)>>,
    sink: &'s mut dyn Sink,
}

/// A column of the file.
struct StoredColumn<'a> {
    outputs: Outputs<'a>,
    /// Those of the current batch, once something needs them.
    texts: Option<Texts>,
}

impl<'a, 's> FromFile<'a, 's> {
    /// For a single file, given which of its rows are chosen, unless that's all of them.
    pub fn new(kernels: &'a TextKernels<'a>, (columns, file): (&'a FileColumns, usize), chosen: Option<OfMorsel<'a>>, buffers: &'a mut Vec<OutputsBuffers>, memory: &'a ReadMemory<'a>, sink: &'s mut dyn Sink) -> Self {
        let stored: Vec<Vec<usize>> = stored_columns(kernels.columns).into_iter().filter(|(number, _)| !columns.has(*number)).map(|(_, outputs)| outputs).collect();
        let mut places = vec![None; kernels.columns.len()];
        for (number, outputs) in stored.iter().enumerate() {
            outputs.iter().enumerate().for_each(|(output, column)| places[*column] = Some((number, output)));
        }
        buffers.resize_with(stored.len().max(buffers.len()), Default::default);
        let column = |(outputs, buffers): (&Vec<usize>, _)| StoredColumn { outputs: Outputs::new(outputs_of(kernels, outputs), buffers, memory), texts: None };
        FromFile { of_file: OfFile::new(kernels, columns, file), chosen, columns: stored.iter().zip(buffers).map(column).collect(), places, sink }
    }

    /// See [`Sink::start_morsel`].
    pub fn start_morsel(&mut self, number: usize) {
        self.sink.start_morsel(number);
    }

    pub fn end_morsel(&mut self) {
        self.sink.end_morsel();
    }

    /// Passes the next rows on. The first ones that are chosen are those of the morsel, and `rows` says which of them these are.
    ///
    /// # Safety
    /// Everything that the reader returns has to be readable as its types say.
    pub unsafe fn batch(&mut self, columns: &mut dyn ReadBatch, rows: Range<usize>) -> Result<()> {
        let FromFile { of_file, chosen, columns: stored, places, sink } = self;
        stored.iter_mut().for_each(|column| column.texts = None);
        let mut batch = FileBatch { columns, of_file, stored, places, rows: rows.len() };
        match chosen {
            Some(chosen) => unsafe { chosen.batch(rows, &mut batch, *sink) },
            None => unsafe { sink.batch(&mut batch, rows.len()) },
        }
    }
}

/// The current batch, as the query wants it.
struct FileBatch<'b, 'a> {
    columns: &'b mut dyn ReadBatch,
    of_file: &'b mut OfFile<'a>,
    stored: &'b mut [StoredColumn<'a>],
    places: &'b [Option<(usize, usize)>],
    rows: usize,
}

impl FileBatch<'_, '_> {
    /// Where a column is, if it's only a column of the file, and nothing is calculated from it.
    fn alone(&self, column: usize) -> Option<usize> {
        let (number, _) = self.places[column]?;
        self.stored[number].outputs.are_only_values().then_some(number)
    }

    fn read(&mut self, column: usize, rows: Option<&[u32]>, are_last: bool) -> Result<Option<ColumnBatch>> {
        if self.of_file.has(column) {
            return self.of_file.read(column, |places| self.columns.places(rows, places)).map(Some);
        }
        let (number, output) = self.places[column].expect("it's a column of the file");
        let StoredColumn { outputs, texts: loaded } = &mut self.stored[number];
        let texts = match *loaded {
            Some(texts) => texts,
            None if self.columns.answers(number) => return Ok(Some(self.columns.answer(number, output, rows, are_last)?)),
            None => match self.columns.read(number, rows.filter(|_| outputs.need_only_some(are_last)))? {
                None => return Ok(None),
                // Nothing is calculated from these, so nothing asks for them again.
                Some(Values::Rows(values)) => return Ok(Some(values)),
                Some(Values::Texts(texts)) => {
                    outputs.start_batch();
                    *loaded.insert(texts)
                }
            },
        };
        // If it's not for all rows, it's for exactly those that something needs now or later.
        outputs.output(texts, output, rows.filter(|_| texts.rows == self.rows)).map(Some)
    }
}

impl Columns for FileBatch<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        Ok(self.read(column, None, false)?.expect("all rows can always be read"))
    }

    fn some(&mut self, column: usize, rows: &[u32], are_last: bool) -> Result<Option<ColumnBatch>> {
        self.read(column, Some(rows), are_last)
    }

    fn has_list_values(&self, column: usize) -> bool {
        self.alone(column).is_some_and(|number| self.columns.has_list_values(number))
    }

    fn list_values(&mut self, column: usize, rows: Option<&mut [u32]>) -> Result<ListValues> {
        let number = self.alone(column).expect("it has some");
        Ok(self.columns.list_values(number, rows)?)
    }

    fn has_items(&self, column: usize) -> bool {
        self.alone(column).is_some_and(|number| self.columns.has_items(number))
    }

    fn items(&mut self, column: usize, places: &[Vec<i64>], rows: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        let number = self.alone(column).expect("it has some");
        Ok(self.columns.items(number, places, rows)?)
    }
}
