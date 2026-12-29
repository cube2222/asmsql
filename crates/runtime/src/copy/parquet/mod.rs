//! Writes Parquet files.
//!
//! ```text
//! threads make rows → pieces of columns → row groups, in order → encoded by whichever thread is free → written in order
//! ```
//!
//! A row group has the same number of rows everywhere but at the end of a file, wherever its rows are from. So files are good to read even if only few rows of each part
//! of a table are left.

mod columns;
mod dictionary;
mod encode;
mod hybrid;
mod schema;
mod snappy;
mod thrift;

use super::{Copy, RowWriter, Target, in_order::{Consumer, InOrder}};
use crate::{Result, limit::Reservation, schedule::{Cancel, Stop, in_parallel}};
use columns::{Column, Piece, Values};
use compiler::{OutputColumn, ParquetOptions, Type};
use encode::{Encoded, row_group, start_of};
use schema::{Field, MAGIC, RowGroup, footer};
use std::{collections::VecDeque, mem::{replace, take}, ops::Range, sync::{Arc, Mutex}};

/// A Parquet file while it's written.
pub struct RowGroups<'a> {
    copy: &'a Copy<'a>,
    options: &'a ParquetOptions,
    fields: Vec<Field>,
    /// Pieces go in here in any order.
    pieces: InOrder<Cutter<'a>>,
    /// Row groups that nobody works on yet.
    ready: Arc<Mutex<VecDeque<Task<'a>>>>,
    /// Finished ones go in here in any order.
    encoded: InOrder<Written<'a>>,
}

/// Some rows of a piece.
type SomeRows<'a> = (Arc<(Piece, Reservation<'a>)>, Range<usize>);

/// A row group that has all of its rows.
struct Task<'a> {
    number: usize,
    rows: Vec<SomeRows<'a>>,
}

/// Puts pieces together.
struct Cutter<'a> {
    /// How many rows a row group has.
    size: usize,
    /// Which of the rows are needed, and how many came so far.
    needed: Range<usize>,
    seen: usize,
    /// The start of the next row group.
    rows: Vec<SomeRows<'a>>,
    count: usize,
    /// How many there were before.
    number: usize,
    ready: Arc<Mutex<VecDeque<Task<'a>>>>,
}

impl<'a> Cutter<'a> {
    fn new(size: usize, ready: Arc<Mutex<VecDeque<Task<'a>>>>) -> Self {
        Cutter { size, needed: 0..usize::MAX, seen: 0, rows: vec![], count: 0, number: 0, ready }
    }

    fn cut(&mut self) {
        let task = Task { number: self.number, rows: take(&mut self.rows) };
        self.ready.lock().unwrap().push_back(task);
        (self.number, self.count) = (self.number + 1, 0);
    }
}

impl<'a> Consumer for Cutter<'a> {
    type Item = (Piece, Reservation<'a>);

    fn take(&mut self, pieces: Vec<Self::Item>) -> Result<()> {
        for piece in pieces {
            let rows = piece.0.rows;
            let [mut start, end] = [self.needed.start, self.needed.end].map(|row| row.saturating_sub(self.seen).min(rows));
            self.seen += rows;
            let piece = Arc::new(piece);
            while start < end {
                let next = end.min(start + self.size - self.count);
                self.rows.push((piece.clone(), start..next));
                self.count += next - start;
                if self.count == self.size {
                    self.cut();
                }
                start = next;
            }
        }
        Ok(())
    }
}

/// What's in the file so far.
struct Written<'a> {
    copy: &'a Copy<'a>,
    bytes: usize,
    row_groups: Vec<RowGroup>,
    are_texts: Vec<bool>,
}

impl<'a> Written<'a> {
    fn new(copy: &'a Copy<'a>, columns: usize) -> Result<Self> {
        let mut file = copy.file.lock().unwrap();
        file.start_again()?;
        file.write(MAGIC)?;
        Ok(Written { copy, bytes: MAGIC.len(), row_groups: vec![], are_texts: vec![true; columns] })
    }
}

impl<'a> Consumer for Written<'a> {
    type Item = (Encoded, Reservation<'a>);

    fn take(&mut self, row_groups: Vec<Self::Item>) -> Result<()> {
        for (Encoded { bytes, mut group, are_texts }, _reservation) in row_groups {
            self.copy.file.lock().unwrap().write(&bytes)?;
            group.start = self.bytes;
            self.bytes += bytes.len();
            self.row_groups.push(group);
            self.are_texts.iter_mut().zip(are_texts).for_each(|(all, is_text)| *all &= is_text);
        }
        Ok(())
    }
}

impl<'a> RowGroups<'a> {
    pub fn new(copy: &'a Copy<'a>, options: &'a ParquetOptions, names: &[String], types: Vec<Type>) -> Result<Self> {
        // There can be other columns after these, which say something about the rows.
        let fields: Vec<Field> = names.iter().zip(types).map(|(name, ty)| Field { name: name.clone(), ty }).collect();
        let (ready, waiting) = (Arc::default(), copy.most_waiting() / 2);
        let pieces = InOrder::new(Cutter::new(options.row_group, Arc::clone(&ready)), waiting);
        Ok(RowGroups { copy, options, pieces, ready, encoded: InOrder::new(Written::new(copy, fields.len())?, waiting), fields })
    }

    /// Encodes row groups for as long as there are some.
    fn encode_ready(&self, stop: &Stop) -> Result<()> {
        loop {
            let Some(task) = self.ready.lock().unwrap().pop_front() else { return Ok(()) };
            self.encoded.start(task.number);
            let number = task.number;
            encode(self.copy, self.options, &self.fields, &self.encoded, task)?;
            self.encoded.wait(number, || stop.is_stopped());
        }
    }
}

fn encode<'a>(copy: &'a Copy<'a>, options: &ParquetOptions, fields: &[Field], to: &InOrder<Written<'a>>, Task { number, rows }: Task) -> Result<()> {
    let some: Vec<(&Piece, Range<usize>)> = rows.iter().map(|(piece, rows)| (&piece.0, rows.clone())).collect();
    let encoded = row_group(fields, &some, options);
    drop(rows);
    let bytes = encoded.bytes.capacity();
    to.end(number, Some(((encoded, copy.memory.reserve(bytes)?), bytes)))
}

impl Target for RowGroups<'_> {
    fn start_again(&self) -> Result<()> {
        self.ready.lock().unwrap().clear();
        self.pieces.start_again(Cutter::new(self.options.row_group, self.ready.clone()));
        self.encoded.start_again(Written::new(self.copy, self.fields.len())?);
        Ok(())
    }

    fn only(&self, needed: Range<usize>) {
        self.pieces.change(|cutter| cutter.needed = needed);
    }

    fn writer(&self, stop: Stop, _: bool) -> Box<dyn RowWriter + Send + '_> {
        Box::new(ColumnWriter { to: self, stop, part: 0, piece: None, are_different: vec![false; self.fields.len()], reservation: self.copy.memory.nothing() })
    }

    fn finish(self: Box<Self>, cancel: &Cancel) -> Result<usize> {
        let RowGroups { copy, options, fields, pieces, ready, encoded } = *self;
        let mut cutter = pieces.finish()?;
        if cutter.count > 0 {
            cutter.cut();
        }
        let rest: Vec<Task> = take(&mut *ready.lock().unwrap()).into();
        in_parallel(copy.threads.min(rest.len().max(1)), rest.into_iter(), cancel, || Ok(()), |(), task| encode(copy, options, &fields, &encoded, task))?;
        let Written { row_groups, are_texts, .. } = encoded.finish()?;
        let rows = row_groups.iter().map(|group| group.rows).sum();
        copy.file.lock().unwrap().write(&footer(&fields, &are_texts, row_groups))?;
        Ok(rows)
    }
}

/// A thread's end of it.
struct ColumnWriter<'a, 'b> {
    to: &'a RowGroups<'b>,
    stop: Stop,
    /// The number of the part of the table that the rows are from.
    part: usize,
    piece: Option<Piece>,
    /// Columns with texts of which hardly any came twice, so there's no need to look for that again.
    are_different: Vec<bool>,
    reservation: Reservation<'b>,
}

impl<'b> ColumnWriter<'_, 'b> {
    fn take_piece(&mut self) -> Option<((Piece, Reservation<'b>), usize)> {
        let piece = self.piece.take()?;
        self.are_different.iter_mut().zip(&piece.columns).for_each(|(are_different, column)| *are_different = matches!(column.values, Values::Bytes(_)));
        let size = piece.size();
        Some(((piece, replace(&mut self.reservation, self.to.copy.memory.nothing())), size))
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
        self.reservation.grow_to(piece.size())?;
        if piece.rows < self.to.copy.options.piece {
            return Ok(());
        }
        let (piece, size) = self.take_piece().expect("there's one");
        self.to.pieces.add(self.part, piece, size)?;
        // Encoding is better than waiting.
        loop {
            self.to.encode_ready(&self.stop)?;
            self.to.pieces.wait(self.part, || self.stop.is_stopped() || !self.to.ready.lock().unwrap().is_empty());
            if self.stop.is_stopped() || self.to.ready.lock().unwrap().is_empty() {
                return Ok(());
            }
        }
    }

    fn end_part(&mut self) -> Result<()> {
        let last = self.take_piece();
        self.to.pieces.end(self.part, last)?;
        self.to.encode_ready(&self.stop)
    }

    fn pass_on_rest(&mut self) -> Result<()> {
        let Some((piece, size)) = self.take_piece() else { return Ok(()) };
        self.to.pieces.add(self.part, piece, size)
    }
}
