//! Writes Parquet files.
//!
//! ```text
//! threads make rows → pieces of columns → row groups, in order → encoded by whichever thread is free → written in order
//! ```
//!
//! A row group has the same number of rows everywhere but at the end of a file, wherever its rows are from. So files are good to read even if only few rows of each part
//! of a table are left. Only if there are many partitions, and all of them together would need too much memory, some have fewer.

mod bloom;
mod bounds;
mod columns;
mod delta;
mod dictionary;
mod encode;
mod hybrid;
mod index;
mod schema;
mod snappy;
mod thrift;
mod xxh64;

use super::{Copy, RowWriter, Target, in_order::{Consumer, InOrder}, jobs::{Done, Jobs}, partitions::PartitionReader};
use crate::{Result, limit::Reservation, schedule::{Cancel, Stop}};
use columns::{Column, Piece, Values};
use compiler::{OutputColumn, ParquetOptions, Type};
use encode::{Encoded, row_group, start_of};
use schema::{Field, Leaf, MAGIC, RowGroup, end};
use std::{mem::{replace, take}, ops::Range, sync::Arc};

/// A Parquet file while it's written.
pub struct RowGroups<'a> {
    copy: &'a Copy<'a>,
    options: &'a ParquetOptions,
    fields: Vec<Field>,
    /// The columns with values in them.
    leaves: Vec<Leaf>,
    /// How many columns the rows have for that.
    width: usize,
    /// Pieces go in here in any order.
    pieces: InOrder<Cutter<'a>>,
    /// Row groups that have all of their rows.
    row_groups: Arc<RowsOfGroups<'a>>,
}

type RowsOfGroups<'a> = Jobs<Task<'a>, Written<'a>>;

/// Some rows of a piece.
type SomeRows<'a> = (Arc<(Piece, Reservation<'a>)>, Range<usize>);

/// A row group that has all of its rows.
struct Task<'a> {
    /// The number of its file.
    file: usize,
    rows: Vec<SomeRows<'a>>,
}

/// Puts pieces together.
struct Cutter<'a> {
    copy: &'a Copy<'a>,
    /// How many rows a row group has.
    size: usize,
    /// Which of the rows are needed, and how many came so far.
    needed: Range<usize>,
    seen: usize,
    /// The start of the next row group of each file.
    files: Vec<Start<'a>>,
    row_groups: Arc<RowsOfGroups<'a>>,
    /// Files that got rows since all of them had their own copy of them, and how many bytes the pieces with these have.
    changed: Vec<usize>,
    new: usize,
    /// About how many bytes the rows of all files have together, and how many are fine.
    held: usize,
    most_held: usize,
}

/// The start of a row group.
#[derive(Default)]
struct Start<'a> {
    rows: Vec<SomeRows<'a>>,
    count: usize,
    bytes: usize,
    /// How many of `rows` are pieces that nobody else needs.
    own: usize,
}

/// Rows that a thread passes on.
struct Passed<'a> {
    piece: Piece,
    /// Which of the rows belong to which file, if there are partitions.
    parts: Vec<(u32, Range<usize>)>,
    reservation: Reservation<'a>,
}

impl<'a> Cutter<'a> {
    fn new(copy: &'a Copy<'a>, size: usize, row_groups: Arc<RowsOfGroups<'a>>) -> Self {
        Cutter { copy, size, needed: 0..usize::MAX, seen: 0, files: vec![], row_groups, changed: vec![], new: 0, held: 0, most_held: copy.memory.left() / 4 }
    }

    /// Adds some rows of a piece to a file. Each has about so many bytes.
    fn add(&mut self, file: usize, piece: &Arc<(Piece, Reservation<'a>)>, rows: Range<usize>, bytes: usize) {
        if self.files.len() <= file {
            self.files.resize_with(file + 1, Start::default);
        }
        let mut start = rows.start;
        while start < rows.end {
            let to = &mut self.files[file];
            if to.rows.len() == to.own {
                self.changed.push(file);
            }
            let end = rows.end.min(start + self.size - to.count);
            to.rows.push((piece.clone(), start..end));
            to.count += end - start;
            to.bytes += bytes * (end - start);
            self.held += bytes * (end - start);
            if to.count == self.size {
                self.cut(file);
            }
            start = end;
        }
    }

    /// What a file has so far becomes a row group.
    fn cut(&mut self, file: usize) {
        let Start { rows, bytes, .. } = take(&mut self.files[file]);
        self.held -= bytes;
        self.row_groups.add(Task { file, rows });
    }

    /// A piece stays in memory for as long as any file needs a single row of it. So from time to time, each file gets a copy of its own rows.
    fn copy_rows(&mut self) -> Result<()> {
        for file in take(&mut self.changed) {
            let start = &mut self.files[file];
            let new: Vec<SomeRows> = start.rows.drain(start.own..).collect();
            if new.is_empty() {
                continue;
            }
            let some: Vec<(&Piece, Range<usize>)> = new.iter().map(|(piece, rows)| (&piece.0, rows.clone())).collect();
            let piece = Piece { rows: some.iter().map(|(_, rows)| rows.len()).sum(), columns: (0..some[0].0.columns.len()).map(|number| Column::gather(&some, number)).collect() };
            let (rows, reservation) = (piece.rows, self.copy.memory.reserve(piece.size())?);
            start.rows.push((Arc::new((piece, reservation)), 0..rows));
            start.own = start.rows.len();
        }
        self.new = 0;
        Ok(())
    }

    /// If all files together have too many rows, those with the most become row groups early.
    fn cut_largest(&mut self) {
        let mut files: Vec<usize> = (0..self.files.len()).filter(|file| self.files[*file].count > 0).collect();
        files.sort_unstable_by_key(|file| std::cmp::Reverse(self.files[*file].bytes));
        for file in files {
            if self.held <= self.most_held / 2 {
                break;
            }
            self.cut(file);
        }
    }

    fn cut_all(mut self) {
        (0..self.files.len()).filter(|file| self.files[*file].count > 0).collect::<Vec<_>>().into_iter().for_each(|file| self.cut(file));
    }
}

impl<'a> Consumer for Cutter<'a> {
    type Item = Passed<'a>;

    fn take(&mut self, pieces: Vec<Self::Item>) -> Result<()> {
        for Passed { piece, parts, reservation } in pieces {
            let (rows, size) = (piece.rows, piece.size());
            let bytes = size / rows.max(1);
            let [start, end] = [self.needed.start, self.needed.end].map(|row| row.saturating_sub(self.seen).min(rows));
            self.seen += rows;
            let piece = Arc::new((piece, reservation));
            if !self.copy.has_partitions() {
                self.add(0, &piece, start..end, bytes);
                continue;
            }
            parts.into_iter().for_each(|(file, rows)| self.add(file as usize, &piece, rows, bytes));
            self.new += size;
            if self.new > self.copy.most_waiting() / 2 {
                self.copy_rows()?;
            }
            if self.held > self.most_held {
                self.cut_largest();
            }
        }
        Ok(())
    }
}

/// What's in a file so far.
struct FileSoFar {
    bytes: usize,
    row_groups: Vec<RowGroup>,
    are_texts: Vec<bool>,
}

/// What's in all files so far.
struct Written<'a> {
    copy: &'a Copy<'a>,
    columns: usize,
    files: Vec<Option<FileSoFar>>,
}

impl<'a> Written<'a> {
    fn new(copy: &'a Copy<'a>, columns: usize) -> Result<Self> {
        copy.files.lock().unwrap().start_again()?;
        let mut written = Written { copy, columns, files: vec![] };
        // A single file is there in any case.
        if !copy.has_partitions() {
            written.file(0)?;
        }
        Ok(written)
    }

    fn file(&mut self, number: usize) -> Result<&mut FileSoFar> {
        if self.files.len() <= number {
            self.files.resize_with(number + 1, || None);
        }
        if self.files[number].is_none() {
            self.copy.write(number, MAGIC)?;
            self.files[number] = Some(FileSoFar { bytes: MAGIC.len(), row_groups: vec![], are_texts: vec![true; self.columns] });
        }
        Ok(self.files[number].as_mut().expect("it's there now"))
    }

    /// Returns how many rows there are.
    fn finish(self, fields: &[Field]) -> Result<usize> {
        let mut rows = 0;
        for (number, file) in self.files.into_iter().enumerate() {
            let Some(FileSoFar { bytes, row_groups, are_texts }) = file else { continue };
            rows += row_groups.iter().map(|group| group.rows).sum::<usize>();
            self.copy.write(number, &end(fields, &are_texts, row_groups, bytes))?;
        }
        Ok(rows)
    }
}

impl<'a> Consumer for Written<'a> {
    /// With the number of its file.
    type Item = (usize, Encoded, Reservation<'a>);

    fn take(&mut self, row_groups: Vec<Self::Item>) -> Result<()> {
        for (number, Encoded { bytes, mut group, are_texts }, _reservation) in row_groups {
            let copy = self.copy;
            let file = self.file(number)?;
            copy.write(number, &bytes)?;
            group.start = file.bytes;
            file.bytes += bytes.len();
            file.row_groups.push(group);
            file.are_texts.iter_mut().zip(are_texts).for_each(|(all, is_text)| *all &= is_text);
        }
        Ok(())
    }
}

impl<'a> RowGroups<'a> {
    pub fn new(copy: &'a Copy<'a>, options: &'a ParquetOptions, columns: &[(String, Type)]) -> Result<Self> {
        // The last one can say in which file a row goes.
        let fields: Vec<Field> = columns[..columns.len() - copy.has_partitions() as usize].iter().map(|(name, ty)| Field { name: name.clone(), ty: *ty }).collect();
        let (leaves, width) = (Leaf::of(&fields), fields.iter().map(|field| field.ty.stored_types().len()).sum());
        let waiting = copy.most_waiting() / 2;
        let row_groups = Arc::new(Jobs::new(Written::new(copy, leaves.len())?, waiting));
        Ok(RowGroups { copy, options, pieces: InOrder::new(Cutter::new(copy, options.row_group, row_groups.clone()), waiting), row_groups, fields, leaves, width })
    }

    /// Encodes row groups for as long as there are some.
    fn encode(&self, stop: &Stop) -> Result<()> {
        self.row_groups.work(stop, |task| encode(self.copy, self.options, &self.leaves, task))
    }
}

fn encode<'a>(copy: &'a Copy<'a>, options: &ParquetOptions, leaves: &[Leaf], Task { file, rows }: Task) -> Done<Written<'a>> {
    let some: Vec<(&Piece, Range<usize>)> = rows.iter().map(|(piece, rows)| (&piece.0, rows.clone())).collect();
    let encoded = row_group(leaves, &some, options, copy.to.compression);
    drop(rows);
    let bytes = encoded.bytes.capacity();
    Ok(((file, encoded, copy.memory.reserve(bytes)?), bytes))
}

impl Target for RowGroups<'_> {
    fn start_again(&self) -> Result<()> {
        self.row_groups.start_again(Written::new(self.copy, self.leaves.len())?);
        self.pieces.start_again(Cutter::new(self.copy, self.options.row_group, self.row_groups.clone()));
        Ok(())
    }

    fn can_leave_out(&self) -> bool {
        !self.copy.has_partitions()
    }

    fn only(&self, needed: Range<usize>) {
        self.pieces.change(|cutter| cutter.needed = needed);
    }

    fn writer(&self, stop: Stop, _: bool) -> Box<dyn RowWriter + Send + '_> {
        let partitions = self.copy.has_partitions().then(|| (PartitionReader::new(&self.copy.partitions), vec![]));
        Box::new(ColumnWriter { to: self, stop, partitions, part: 0, piece: None, are_different: vec![false; self.width], reservation: self.copy.memory.nothing() })
    }

    fn finish(self: Box<Self>, cancel: &Cancel) -> Result<usize> {
        let RowGroups { copy, options, fields, leaves, pieces, row_groups, .. } = *self;
        pieces.finish()?.cut_all();
        let row_groups = Arc::into_inner(row_groups).expect("whoever adds something is gone");
        row_groups.finish(copy.threads, cancel, |task| encode(copy, options, &leaves, task))?.finish(&fields)
    }
}

/// A thread's end of it.
struct ColumnWriter<'a, 'b> {
    to: &'a RowGroups<'b>,
    stop: Stop,
    /// If there are several files, which one each row of the piece belongs to.
    partitions: Option<(PartitionReader<'a>, Vec<u32>)>,
    /// The number of the part of the table that the rows are from.
    part: usize,
    piece: Option<Piece>,
    /// Columns with texts of which hardly any came twice, so there's no need to look for that again.
    are_different: Vec<bool>,
    reservation: Reservation<'b>,
}

impl<'b> ColumnWriter<'_, 'b> {
    fn take_piece(&mut self) -> Option<(Passed<'b>, usize)> {
        let mut piece = self.piece.take()?;
        self.are_different.iter_mut().zip(&piece.columns).for_each(|(are_different, column)| *are_different = matches!(column.values, Values::Bytes(_)));
        let mut parts = vec![];
        if let Some((reader, partitions)) = &mut self.partitions {
            let clustered = reader.clustered(partitions);
            if let Some(order) = clustered.order {
                piece = piece.in_order(&order);
            }
            parts = clustered.parts;
            partitions.clear();
        }
        let size = piece.size();
        Some((Passed { piece, parts, reservation: replace(&mut self.reservation, self.to.copy.memory.nothing()) }, size))
    }
}

impl RowWriter for ColumnWriter<'_, '_> {
    fn start_part(&mut self, number: usize) {
        self.part = number;
        self.to.pieces.start(number);
    }

    unsafe fn add(&mut self, rows: &[i64], width: usize, outputs: &[OutputColumn]) -> Result<()> {
        let piece = self.piece.get_or_insert_with(|| Piece { rows: 0, columns: outputs.iter().zip(&self.are_different).map(|(output, are_different)| Column::new(start_of(output.ty, *are_different), output)).collect() });
        for (column, output) in piece.columns.iter_mut().zip(outputs) {
            unsafe { column.add(rows, width, output) };
        }
        piece.rows += rows.len() / width;
        if let Some((reader, partitions)) = &mut self.partitions {
            unsafe { reader.add(rows, width, &outputs[self.to.width], partitions) };
        }
        self.reservation.grow_to(piece.size())?;
        if piece.rows < self.to.copy.options.piece {
            return Ok(());
        }
        let (piece, size) = self.take_piece().expect("there's one");
        self.to.pieces.add(self.part, piece, size)?;
        // Encoding is better than waiting.
        loop {
            self.to.encode(&self.stop)?;
            self.to.pieces.wait(self.part, || self.stop.is_stopped() || !self.to.row_groups.is_empty());
            if self.stop.is_stopped() || self.to.row_groups.is_empty() {
                return Ok(());
            }
        }
    }

    fn end_part(&mut self) -> Result<()> {
        let last = self.take_piece();
        self.to.pieces.end(self.part, last)?;
        self.to.encode(&self.stop)
    }

    fn pass_on_rest(&mut self) -> Result<()> {
        let Some((piece, size)) = self.take_piece() else { return Ok(()) };
        self.to.pieces.add(self.part, piece, size)
    }
}
