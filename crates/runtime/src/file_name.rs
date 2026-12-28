//! The column `filename`, which every table that's made of files has, unless there's one with that name in the files. It isn't a part of `*`, and nothing happens
//! for it if a query doesn't use it.
//!
//! It's the same for a whole file. So a function of it, such as `split_part(filename, '/', 2)`, is only calculated once for each part of a file that a thread
//! reads, and files that don't pass a filter about it are never read. If that's clear before anything runs, they aren't even
//! [opened](crate::Engine).

use crate::{
    Result,
    batch::{Results, TextKernels},
    sink::BATCH,
    storage::Storage,
};
use compiler::{Column, ColumnBatch, ROWS_PER_STEP, Scan, TEXT_SLACK, Text, Type, UnsupportedColumn};
use std::{ptr::null, slice::from_raw_parts};

pub const FILE_NAME: &str = "filename";

/// The number that the column gets, given those from the files. `None` if one of them has the same name.
pub fn number_among<'a>(names: impl ExactSizeIterator<Item = &'a str> + Clone, unsupported: &'a [UnsupportedColumn]) -> Option<usize> {
    let is_there = names.clone().chain(unsupported.iter().map(|column| &column.name[..])).any(|name| name.eq_ignore_ascii_case(FILE_NAME));
    (!is_there).then_some(names.len())
}

/// What's known about it.
pub fn column() -> Column {
    Column::any(Type::Text, false)
}

/// For each file, whether a scan can need some of its rows. `number` is the one of this column.
pub fn needed_files<'a>(files: impl Iterator<Item = &'a dyn Storage>, scan: &Scan, number: Option<usize>) -> Vec<bool> {
    let filters: Vec<_> = scan.about_texts.iter().filter(|(column, _)| Some(*column) == number).collect();
    let conditions: Vec<_> = scan.text_conditions.iter().filter(|condition| Some(condition.column) == number).collect();
    let is_needed = |file: &dyn Storage| {
        let name = file.name();
        let name = name.as_bytes();
        conditions.iter().all(|condition| condition.can_hold(Some(name), Some(name))) && filters.iter().all(|(_, filter)| filter.can_hold_for(name))
    };
    files.map(|file| filters.is_empty() && conditions.is_empty() || is_needed(file)).collect()
}

/// The column in the rows of a single file.
pub struct FileName<'a> {
    kernels: &'a TextKernels<'a>,
    file: &'a dyn Storage,
    /// The name, with some room after it, and its length.
    name: Option<(Vec<u8>, usize)>,
    /// For each column of the query, its values for a whole batch, once something needs them.
    values: Vec<Vec<u8>>,
    results: Vec<Results>,
}

impl<'a> FileName<'a> {
    pub fn new(kernels: &'a TextKernels<'a>, file: &'a dyn Storage) -> Self {
        FileName { kernels, file, name: None, values: vec![], results: vec![] }
    }

    /// The name, or a function of it. It's the same for any rows.
    pub fn column(&mut self, column: usize) -> Result<ColumnBatch> {
        let columns = self.kernels.columns;
        self.values.resize_with(columns.len(), Vec::new);
        self.results.resize_with(columns.len(), Results::default);
        if self.values[column].is_empty() {
            let (name, len) = self.name.get_or_insert_with(|| {
                let mut name = self.file.name().into_bytes();
                let len = name.len();
                name.resize(len + TEXT_SLACK, 0);
                (name, len)
            });
            let texts = [Text::new(&name[..*len]); 1 + TEXT_SLACK / size_of::<Text>()];
            let value = self.kernels.calculate(&mut self.results, column, texts.as_ptr(), 1)?;
            self.values[column] = unsafe { from_raw_parts(value, columns[column].ty.width()) }.repeat(BATCH + ROWS_PER_STEP);
        }
        Ok(ColumnBatch { values: self.values[column].as_ptr(), valid: null() })
    }
}
