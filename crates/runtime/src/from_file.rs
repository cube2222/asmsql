//! Between the readers of files and queries. A reader only has [the columns of its file](ReadBatch). This makes of them what a query wants: [functions of texts](crate::outputs), the
//! [columns that come from the name of the file](crate::file_columns), and only the rows that are needed, if it's [known](crate::chosen) which ones that is.

use crate::{
    Error, Result,
    batch::{Columns, InFiles, TextKernels},
    chosen::OfMorsel,
    file_columns::{FileColumns, OfFile},
    limit::ReadMemory,
    outputs::{Outputs, OutputsBuffers, outputs_of},
    sink::Sink,
};
use compiler::ColumnBatch;
use extension::{ListValues, ReadBatch, Values};
use std::ops::Range;

/// What a reader passes its batches on to.
pub struct FromFile<'a, 's> {
    of_file: OfFile<'a>,
    chosen: Option<OfMorsel<'a>>,
    kernels: &'a TextKernels<'a>,
    in_files: &'a InFiles,
    columns: Vec<StoredColumn<'a>>,
    memory: &'a ReadMemory<'a>,
    sink: &'s mut dyn Sink,
}

/// A column of the file.
struct StoredColumn<'a> {
    /// Only once something is calculated from it, or it has a dictionary.
    outputs: Option<Outputs<'a>>,
    buffers: Option<&'a mut OutputsBuffers>,
    /// What was read of it in the current batch, if something is calculated from it, and for how many rows.
    loaded: Option<(Loaded, usize)>,
}

#[derive(Clone, Copy)]
enum Loaded {
    Values(Values),
    /// See [`ReadBatch::unread`].
    Unread(ColumnBatch),
}

impl<'a, 's> FromFile<'a, 's> {
    /// For a single file, given which of its rows are chosen, unless that's all of them.
    pub fn new(kernels: &'a TextKernels<'a>, (columns, file): (&'a FileColumns, usize), chosen: Option<OfMorsel<'a>>, buffers: &'a mut Vec<OutputsBuffers>, memory: &'a ReadMemory<'a>, sink: &'s mut dyn Sink) -> Self {
        let in_files = kernels.in_files(columns.count_in_files());
        let count = in_files.columns.len();
        buffers.resize_with(count.max(buffers.len()), Default::default);
        let stored = buffers.iter_mut().take(count).map(|buffers| StoredColumn { outputs: None, buffers: Some(buffers), loaded: None }).collect();
        FromFile { of_file: OfFile::new(kernels, columns, file), chosen, kernels, in_files, columns: stored, memory, sink }
    }

    /// If the next morsels are from this one. A thread can also go on with a morsel of another file that had to wait.
    pub fn start_file(&mut self, file: usize) {
        self.of_file.start(file);
    }

    /// See [`Sink::start_morsel`], and the same goes for the others.
    pub fn start_morsel(&mut self, number: usize) {
        self.sink.start_morsel(number);
    }

    pub fn end_morsel(&mut self) {
        self.sink.end_morsel();
    }

    pub fn ends_at_errors(&self) -> bool {
        self.sink.ends_at_errors()
    }

    pub fn fail(&mut self, error: Error) -> Result<()> {
        self.sink.fail(error)
    }

    /// Passes the next rows on. The first ones that are chosen are those of the morsel, and `rows` says which of them these are.
    ///
    /// # Safety
    /// Everything that the reader returns has to be readable as its types say.
    pub unsafe fn batch(&mut self, columns: &mut dyn ReadBatch, rows: Range<usize>) -> Result<()> {
        let FromFile { of_file, chosen, kernels, in_files, columns: stored, memory, sink } = self;
        stored.iter_mut().for_each(|column| column.loaded = None);
        let mut batch = FileBatch { columns, of_file, kernels, in_files, stored, memory, rows: rows.len() };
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
    kernels: &'a TextKernels<'a>,
    in_files: &'a InFiles,
    stored: &'b mut [StoredColumn<'a>],
    memory: &'a ReadMemory<'a>,
    rows: usize,
}

impl FileBatch<'_, '_> {
    /// Where a column is, if it's only a column of the file, and nothing is calculated from it.
    fn alone(&self, column: usize) -> Option<usize> {
        let (number, _) = self.in_files.places[column]?;
        self.kernels.is_plain(self.in_files, number).then_some(number)
    }

    fn read(&mut self, column: usize, rows: Option<&[u32]>, are_last: bool) -> Result<Option<ColumnBatch>> {
        if self.of_file.has(column) {
            return self.of_file.read(column, |places| self.columns.places(rows, places)).map(Some);
        }
        let (number, output) = self.in_files.places[column].expect("it's a column of the file");
        let wanted = &self.in_files.columns[number].1;
        let StoredColumn { outputs, buffers, loaded } = &mut self.stored[number];
        let (values, read) = match *loaded {
            Some(loaded) => loaded,
            None if self.columns.answers(number) => return Ok(Some(self.columns.answer(number, output, rows, are_last)?)),
            None => {
                // Nothing needs the rest of the batch later.
                let only = rows.filter(|_| are_last || wanted.len() == 1);
                let asked = only.map_or(self.rows, |only| only.len());
                let unread = if self.kernels.is_within_json(self.in_files, number) { self.columns.unread(number, only)? } else { None };
                let read = match unread {
                    Some(unread) => (Loaded::Unread(unread), asked),
                    None => match self.columns.read(number, only)? {
                        None => return Ok(None),
                        // Nothing asks for these again.
                        Some(Values::Rows(values)) if self.kernels.is_plain(self.in_files, number) => return Ok(Some(values)),
                        Some(values) => (Loaded::Values(values), if let Values::Texts(texts) = values { texts.rows } else { asked }),
                    },
                };
                outputs.get_or_insert_with(|| Outputs::new(outputs_of(self.kernels, wanted), buffers.take().expect("it's only made once"), self.memory)).start_batch();
                *loaded.insert(read)
            }
        };
        // If these aren't all rows, they are exactly those that something needs now or later.
        let rows = rows.filter(|_| read == self.rows);
        let outputs = outputs.as_mut().expect("something is calculated from it");
        match values {
            Loaded::Values(Values::Rows(values)) => outputs.in_place(values, read, output, rows),
            Loaded::Values(Values::Texts(texts)) => outputs.output(texts, output, rows),
            Loaded::Unread(unread) => {
                let kernels: Vec<_> = wanted.iter().map(|column| &self.in_files.of_unread[*column]).collect();
                outputs.within_json(unread, (&kernels, &*self.columns), read, output, rows)
            }
        }
        .map(Some)
    }
}

impl Columns for FileBatch<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        Ok(self.read(column, None, false)?.expect("all rows can always be read"))
    }

    fn can_read_all(&mut self) -> bool {
        self.columns.can_read_all()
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
