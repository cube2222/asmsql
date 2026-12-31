//! Goes through the rows of a table, batch by batch. Each thread has a reader of its own.

use crate::{
    Error, Result, Rows,
    convert::Converted,
    kernels::{Found, Reader, Wrong},
    scan::{Part, Plan},
    types::Sent,
};
use extension::{ColumnBatch, ReadBatch, Values};
use std::sync::Arc;

pub struct PartReader {
    plan: Arc<Plan>,
    reader: Reader,
    /// For the columns that need it, by their place in the rows.
    converted: Vec<Option<Converted>>,
    /// The number of the first row of the batch.
    first: u64,
}

impl PartReader {
    pub fn new(plan: Arc<Plan>) -> PartReader {
        let mut converted: Vec<Option<Converted>> = plan.columns.iter().map(|_| None).collect();
        for column in &plan.columns {
            if let Sent::Other(conversion) = &column.reading.sent {
                converted[column.place] = Some(Converted::new(conversion.clone()));
            }
        }
        PartReader { reader: Reader::new(plan.shape.clone()), plan, converted, first: 0 }
    }

    /// Goes on with another part.
    pub fn start(&mut self, Part { rows, first }: Part) {
        self.reader.start(rows);
        self.first = first;
    }

    /// Forgets the part, so that its memory is free. It can still go on with another one.
    pub fn stop(&mut self) {
        self.reader.stop();
    }

    pub fn plan(&self) -> &Arc<Plan> {
        &self.plan
    }

    /// How many bytes it has for itself, without the rows of the part.
    pub fn memory(&self) -> usize {
        self.reader.memory() + self.converted.iter().flatten().map(Converted::memory).sum::<usize>()
    }

    /// Makes the next batch of the part, and returns how many rows it has. After the last one, that's 0. Everything about the batch before isn't valid anymore.
    pub fn next(&mut self) -> Result<usize> {
        self.first += self.reader.count() as u64;
        match self.reader.next() {
            Found::Batch => {}
            Found::End => return Ok(0),
            Found::Broken(_) => return Err(Error::Broken("a row has a value with another size than its type".into())),
        }
        let result = self.reader.finish().and_then(|()| {
            for (place, converted) in self.converted.iter_mut().enumerate() {
                if let Some(converted) = converted {
                    converted.convert(&self.reader, place).map_err(|wrong| (place, wrong))?;
                }
            }
            Ok(())
        });
        result.map_err(|(place, wrong)| self.wrong(place, wrong))?;
        Ok(self.reader.count())
    }

    fn wrong(&self, place: usize, wrong: Wrong) -> Error {
        let name = self.plan.columns.iter().find(|column| column.place == place).map_or("", |column| &column.name);
        Error::Value(format!("the column `{name}` in PostgreSQL {wrong}"))
    }

    pub fn count(&self) -> usize {
        self.reader.count()
    }

    /// One of the columns that were asked for, for generated code. Texts are in the rows of the part.
    pub fn column(&self, column: usize) -> ColumnBatch {
        let place = self.plan.columns[column].place;
        let batch = self.reader.batch(place);
        self.converted[place].as_ref().map_or(batch, |converted| converted.batch(batch.valid))
    }

    /// A single value, for looking at it outside of generated code: a number, or bytes.
    pub fn value(&self, column: usize, row: usize) -> Option<Value<'_>> {
        let place = self.plan.columns[column].place;
        let is_text = self.plan.columns[column].reading.ty.stored_types()[0].is_text();
        (!self.reader.is_null(place, row)).then(|| match (&self.converted[place], is_text) {
            (Some(converted), _) => Value::Bytes(converted.bytes(row)),
            (None, true) => Value::Bytes(self.reader.bytes(place, row)),
            (None, false) => Value::Number(self.reader.number(place, row)),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Number(i64),
    Bytes(&'a [u8]),
}

/// All columns are there already, because they come row by row. So nothing is faster for only some of the rows.
impl ReadBatch for PartReader {
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> extension::Result<Option<Values>> {
        Ok(rows.is_none().then(|| Values::Rows(self.column(column))))
    }

    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>) {
        let first = self.first as i64;
        match rows {
            Some(rows) => places.extend(rows.iter().map(|row| first + *row as i64)),
            None => places.extend(first..first + self.count() as i64),
        }
    }
}

/// So that somebody else can read rows that didn't come from a [`Scan`](crate::scan::Scan).
impl From<Rows> for Part {
    fn from(rows: Rows) -> Part {
        Part { rows, first: 0 }
    }
}
