//! Between the readers of files and queries. A reader only has [the columns of its file](ReadBatch). This makes of them what a query wants: [functions of texts](crate::outputs), the
//! [columns that come from the name of the file](crate::file_columns), and only the rows that are needed, if it's [known](crate::chosen) which ones that is.

use crate::{
    Error, Result,
    batch::{Columns, TextKernels},
    chosen::OfMorsel,
    file_columns::{FileColumns, OfFile},
    limit::ReadMemory,
    outputs::{Outputs, OutputsBuffers, outputs_of},
    sink::Sink,
    wanted::InFiles,
};
use compiler::{ColumnBatch, ColumnType, PipelineColumn, ROWS_PER_STEP};
use extension::{Dictionary, ListValues, NumberDictionary, PassOn, ReadBatch, TextValues, Texts, Values, grouped};
use std::{
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

/// How many rows a table may have. Generated code relies on it, for example when a sum only gets 64 bits. But a table can be wrong about itself, or not know how many there are, and then
/// [`Facts::unknown`](compiler::Facts::unknown) still says that there's a limit.
#[derive(Clone, Copy)]
pub struct RowLimit<'a> {
    pub most: usize,
    /// How many all threads have passed on so far.
    pub rows: &'a AtomicUsize,
    /// Whether the table has pieces that say how many rows they have. Then nothing can be wrong unless the reader is, so it's enough to look after each part. Otherwise, each batch is counted before
    /// anybody gets it.
    pub is_known: bool,
    /// The table for errors. `None` if these are only some of its files: then the statement starts again with all of them.
    pub name: Option<&'a str>,
}

impl RowLimit<'_> {
    fn count(&self, rows: usize) -> Result<()> {
        if self.rows.fetch_add(rows, Relaxed) + rows <= self.most {
            return Ok(());
        }
        let Some(name) = self.name else { return Err(Error::NeedsAllFiles) };
        Err(Error::File(format!("{name}: the table has more rows than the {} that it can have, going by what's known about it", grouped(self.most))))
    }
}

/// What a reader passes its batches on to.
pub struct FromFile<'a, 's> {
    of_file: OfFile<'a>,
    chosen: Option<OfMorsel<'a>>,
    kernels: &'a TextKernels<'a>,
    in_files: &'a InFiles,
    columns: Vec<StoredColumn<'a>>,
    memory: &'a ReadMemory<'a>,
    limit: RowLimit<'a>,
    /// How many rows of the part were passed on, if they aren't counted yet.
    passed: usize,
    sink: &'s mut dyn Sink,
}

/// A column of the file.
struct StoredColumn<'a> {
    /// Only once something is calculated from it, or it has a dictionary.
    outputs: Option<Outputs<'a>>,
    buffers: Option<&'a mut OutputsBuffers>,
    /// What was read of it in the current batch, if something is calculated from it, and for how many rows.
    loaded: Option<(Loaded, usize)>,
    /// Which rows these are, if it isn't all of them.
    only: Vec<u32>,
    /// Where the rows are among those that something needs now.
    positions: Vec<u32>,
}

#[derive(Clone, Copy)]
enum Loaded {
    Values(Values),
    /// See [`ReadBatch::unread`].
    Unread(ColumnBatch),
    /// The reader calculates them. This only says that some were asked for.
    Answers,
}

/// The outputs of a column, which are only made once something needs them.
fn made<'o, 'a>(outputs: &'o mut Option<Outputs<'a>>, buffers: &mut Option<&'a mut OutputsBuffers>, kernels: &'a TextKernels<'a>, wanted: &[usize], memory: &'a ReadMemory<'a>) -> &'o mut Outputs<'a> {
    outputs.get_or_insert_with(|| Outputs::new(outputs_of(kernels, wanted), buffers.take().expect("it's only made once"), memory))
}

/// Where some rows are among others. Both are in order, and have the same after their end as in [`Columns::some`].
fn find_among<'p>(all: &[u32], some: &[u32], positions: &'p mut Vec<u32>) -> &'p [u32] {
    let mut at = 0;
    positions.clear();
    positions.extend(some.iter().map(|row| {
        at += all[at..].iter().position(|other| other == row).expect("nothing needs a row later that wasn't needed before");
        at as u32
    }));
    positions.extend([0; ROWS_PER_STEP]);
    positions.truncate(some.len());
    positions
}

impl<'a, 's> FromFile<'a, 's> {
    /// For a single file, given which of its rows are chosen, unless that's all of them.
    pub fn new((kernels, in_files): (&'a TextKernels<'a>, &'a InFiles), (columns, file): (&'a FileColumns, usize), chosen: Option<OfMorsel<'a>>, buffers: &'a mut Vec<OutputsBuffers>, (memory, limit): (&'a ReadMemory<'a>, RowLimit<'a>), sink: &'s mut dyn Sink) -> Self {
        let count = in_files.outputs.len();
        buffers.resize_with(count.max(buffers.len()), Default::default);
        let stored = buffers.iter_mut().take(count).map(|buffers| StoredColumn { outputs: None, buffers: Some(buffers), loaded: None, only: vec![], positions: vec![] }).collect();
        FromFile { of_file: OfFile::new(kernels, columns, file), chosen, kernels, in_files, columns: stored, memory, limit, passed: 0, sink }
    }

    /// Has to be called after the part.
    pub fn finish(self) -> Result<()> {
        self.limit.count(self.passed)
    }
}

impl PassOn for FromFile<'_, '_> {
    fn start_file(&mut self, file: usize) {
        self.of_file.start(file);
    }

    /// See [`Sink::start_morsel`], and the same goes for the others.
    fn start_morsel(&mut self, number: usize) {
        self.sink.start_morsel(number);
    }

    fn skip_rows(&mut self, rows: usize) {
        self.sink.skip_rows(rows);
    }

    fn end_morsel(&mut self) {
        self.sink.end_morsel();
    }

    fn end_dictionaries(&mut self) -> extension::Result<()> {
        Ok(self.sink.end_dictionaries()?)
    }

    fn ends_at_errors(&self) -> bool {
        self.sink.ends_at_errors()
    }

    fn fail(&mut self, error: extension::Error) -> extension::Result<()> {
        Ok(self.sink.fail(error.into())?)
    }

    /// The first rows that are chosen are those of the morsel.
    unsafe fn batch(&mut self, columns: &mut dyn ReadBatch, rows: Range<usize>) -> extension::Result<()> {
        let FromFile { of_file, chosen, kernels, in_files, columns: stored, memory, limit, passed, sink } = self;
        let count = rows.len();
        if limit.is_known { *passed += count } else { limit.count(count)? }
        stored.iter_mut().for_each(|column| column.loaded = None);
        let mut batch = FileBatch { columns, of_file, kernels, in_files, stored, memory, rows: count };
        let done = match chosen {
            Some(chosen) => unsafe { chosen.batch(rows, &mut batch, *sink) },
            None => unsafe { sink.batch(&mut batch, count) },
        };
        if done.is_err() && !limit.is_known {
            // A reader can pass the same rows on again, one after the other.
            limit.rows.fetch_sub(count, Relaxed);
        }
        done?;
        Ok(())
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
        self.in_files.is_plain(self.kernels.columns, number).then_some(number)
    }

    fn read(&mut self, column: usize, rows: Option<&[u32]>, are_last: bool) -> Result<Option<ColumnBatch>> {
        if self.of_file.has(column) {
            return self.of_file.read(column, |places| self.columns.places(rows, places)).map(Some);
        }
        let (number, output) = self.in_files.places[column].expect("it's a column of the file");
        let wanted = &self.in_files.outputs[number];
        if self.columns.answers(number) {
            return self.answer(number, output, rows, are_last).map(Some);
        }
        if self.stored[number].loaded.is_none()
            && let Some(pattern) = self.in_files.patterns[column]
            && let Some(matches) = self.columns.matching(number, pattern, rows)?
        {
            return Ok(Some(matches));
        }
        let StoredColumn { outputs, buffers, loaded, only: read_rows, positions } = &mut self.stored[number];
        let (values, read) = match *loaded {
            Some(loaded) => loaded,
            None => {
                // Nothing needs the rest of the batch later.
                let only = rows.filter(|_| are_last || wanted.len() == 1);
                let asked = only.map_or(self.rows, |only| only.len());
                read_rows.clear();
                read_rows.extend_from_slice(only.unwrap_or_default());
                let unread = if self.in_files.is_within_json(self.kernels.columns, number) { self.columns.unread(number, only)? } else { None };
                let read = match unread {
                    Some(unread) => (Loaded::Unread(unread), asked),
                    None => match self.columns.read(number, only)? {
                        None => return Ok(None),
                        // Nothing asks for these again.
                        Some(Values::Rows(values)) if self.in_files.is_plain(self.kernels.columns, number) => return Ok(Some(values)),
                        Some(values) => (Loaded::Values(values), if let Values::Texts(texts) = values { texts.rows } else { asked }),
                    },
                };
                made(outputs, buffers, self.kernels, wanted, self.memory).start_batch();
                *loaded.insert(read)
            }
        };
        let rows = match rows {
            Some(rows) if read < self.rows => {
                // If it's known which rows of the table are needed, a filter can come after that, and then something else only needs some of these.
                (rows.len() < read).then(|| find_among(read_rows, rows, positions))
            }
            rows => rows,
        };
        let outputs = outputs.as_mut().expect("something is calculated from it");
        match values {
            Loaded::Values(Values::Rows(values)) => outputs.in_place(values, read, output, rows),
            Loaded::Values(Values::Texts(texts)) => outputs.output(texts, output, rows),
            Loaded::Answers => unreachable!("that was before"),
            Loaded::Unread(unread) => {
                let kernels: Vec<_> = wanted.iter().map(|column| &self.in_files.of_unread[*column]).collect();
                outputs.within_json(unread, (&kernels, &*self.columns), read, output, rows)
            }
        }
        .map(Some)
    }
}

impl FileBatch<'_, '_> {
    /// Something that the reader calculates, or a function of that.
    fn answer(&mut self, number: usize, output: usize, rows: Option<&[u32]>, are_last: bool) -> Result<ColumnBatch> {
        let (columns, wanted) = (self.kernels.columns, &self.in_files.outputs[number]);
        let StoredColumn { outputs, buffers, loaded, .. } = &mut self.stored[number];
        let mut asked = wanted[output];
        while let Some(of) = columns[asked].of {
            asked = of;
        }
        let question = self.in_files.asks(columns, number).position(|column| column == asked).expect("it's one of them");
        let answer = self.columns.answer(number, question, rows, are_last)?;
        if asked == wanted[output] {
            return Ok(answer);
        }
        let outputs = made(outputs, buffers, self.kernels, wanted, self.memory);
        if loaded.is_none() {
            outputs.start_batch();
            *loaded = Some((Loaded::Answers, self.rows));
        }
        outputs.of_answer(answer, rows.map_or(self.rows, |rows| rows.len()), output)
    }
}

impl Columns for FileBatch<'_, '_> {
    /// Codes of texts are kept, so that something else can still need the texts.
    fn dictionary(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<NumberDictionary>> {
        let Some((number, _)) = self.in_files.places[column].filter(|_| !self.of_file.has(column)) else { return Ok(None) };
        let PipelineColumn { ty, function, .. } = &self.kernels.columns[column];
        if function.is_some() || self.columns.answers(number) {
            return Ok(None);
        }
        let StoredColumn { outputs, buffers, loaded, only: read_rows, .. } = &mut self.stored[number];
        // Something else could need functions of the same texts in other rows.
        let is_plain = self.in_files.is_plain(self.kernels.columns, number);
        let rows = rows.filter(|_| is_plain);
        if *ty != ColumnType::Text {
            return Ok(if is_plain && loaded.is_none() { self.columns.dictionary(number)? } else { None });
        }
        if loaded.is_some_and(|(_, read)| read < self.rows) {
            // Only some of these rows may be needed now, and that's rare.
            return Ok(None);
        }
        if loaded.is_none() {
            read_rows.clear();
            read_rows.extend_from_slice(rows.unwrap_or_default());
            let Some(values) = self.columns.read(number, rows)? else { return Ok(None) };
            let read = if let Values::Texts(texts) = values { texts.rows } else { rows.map_or(self.rows, |rows| rows.len()) };
            made(outputs, buffers, self.kernels, &self.in_files.outputs[number], self.memory).start_batch();
            *loaded = Some((Loaded::Values(values), read));
        }
        let Some((Loaded::Values(Values::Texts(Texts { values: TextValues::Codes(_, Dictionary { entries, count, number }), .. })), _)) = *loaded else { return Ok(None) };
        Ok(Some(NumberDictionary { entries: entries.cast(), count, number, codes: count }))
    }

    fn read_as(&mut self, column: usize, rows: Option<&[u32]>, numbers: &[u32]) -> Result<*const u32> {
        let (number, _) = self.in_files.places[column].expect("it has a dictionary");
        let StoredColumn { outputs, loaded, .. } = &mut self.stored[number];
        let Some((Loaded::Values(Values::Texts(texts)), _)) = *loaded else {
            return Ok(self.columns.read_as(number, rows, Some(numbers))?.values.cast());
        };
        Ok(outputs.as_mut().expect("the texts are there").as_numbers(texts, rows, numbers))
    }

    fn codes(&mut self, column: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        let (number, _) = self.in_files.places[column].expect("it has a dictionary");
        let StoredColumn { outputs, loaded, .. } = &mut self.stored[number];
        let Some((Loaded::Values(Values::Texts(texts)), _)) = *loaded else { return Ok(self.columns.read_as(number, rows, None)?) };
        Ok(outputs.as_mut().expect("the texts are there").codes(texts, rows))
    }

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
