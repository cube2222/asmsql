//! Calls the kernel. This is the only place of the crate with unsafe code for it, so everything that it relies on is checked here: where it reads, and that there's room for what it writes.

#![allow(unsafe_code)]

use super::{Kind, Shape, UUID_ROOM, generate::generate};
use crate::{Rows, rows::SLACK};
use extension::{BATCH, Bytes, ColumnBatch, SharedKernels, TEXT_SLACK};
use std::ptr::null;

type Function = unsafe extern "C" fn(row: *const u8, last: *const u8, count: usize, columns: *const [*mut u8; 2], notes: *mut u64, results: *mut Results) -> usize;

#[repr(C)]
struct Results {
    next: *const u8,
    notes: *const u64,
}

static KERNELS: SharedKernels<Shape> = SharedKernels::new();

/// Takes rows with the same shape apart, up to [`BATCH`] at a time. A thread can use it for any number of buffers.
pub struct Reader {
    shape: Shape,
    function: Function,
    rows: Option<Rows>,
    /// Where the next batch starts in there.
    at: usize,
    /// How many rows the batch has.
    count: usize,
    columns: Vec<Column>,
    /// Room for a note about every value that could need one.
    notes: Vec<u64>,
    unusual: Vec<Unusual>,
    /// The bytes of unusual values that need an address.
    long: Vec<u8>,
}

struct Column {
    /// Enough for a batch, in the order that the column needs.
    values: Vec<u64>,
    /// A bit for each row that isn't null. Empty if there can't be any nulls.
    valid: Vec<u64>,
}

/// A value that the kernel has left to somebody else, because it's rare: an infinite date, or a decimal with many digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unusual {
    pub column: usize,
    pub row: usize,
    /// Where it starts in the rows, after its size.
    pub start: usize,
}

/// What [`Reader::next`] has found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// A batch with at least one row. All values that are [unusual](Reader::unusual) still have to be replaced.
    Batch,
    /// There are no more rows.
    End,
    /// The next row isn't as it should be. It starts here.
    Broken(usize),
}

impl Reader {
    pub fn new(shape: Shape) -> Reader {
        // The type is the one that all of them are generated for.
        let function = unsafe { KERNELS.get(shape.clone(), generate) };
        // The texts of UUIDs come after the values.
        let texts = |kind: Kind| if kind == Kind::Uuid { BATCH * UUID_ROOM + TEXT_SLACK } else { 0 };
        let column = |kind: Kind, nullable: bool| Column { values: vec![0; (BATCH * kind.width() + texts(kind)) / 8], valid: vec![0; if nullable { BATCH / 64 } else { 0 }] };
        let columns = shape.fields.iter().map(|field| column(field.kind, field.nullable)).collect();
        // Whole numbers and texts never need a note.
        let noted = shape.fields.iter().filter(|field| !matches!(field.kind, Kind::Number { .. } | Kind::Boolean | Kind::Uuid | Kind::Bytes)).count();
        Reader { shape, function, rows: None, at: 0, count: 0, columns, notes: vec![0; noted * BATCH], unusual: vec![], long: vec![] }
    }

    /// Goes on with other rows. The ones before that are gone, and so are their texts.
    pub fn start(&mut self, rows: Rows) {
        (self.rows, self.at, self.count) = (Some(rows), 0, 0);
    }

    /// Reads the next batch. After that, everything about the one before isn't valid anymore.
    pub fn next(&mut self) -> Found {
        (self.count, self.unusual) = (0, std::mem::take(&mut self.unusual));
        self.unusual.clear();
        let Some(rows) = &self.rows else { return Found::End };
        let (all, range) = rows.with_slack();
        if self.at == range.len() {
            return Found::End;
        }
        assert!(self.at < range.len() && range.end + SLACK <= all.len(), "there has to be room after the last row");
        for Column { valid, .. } in &mut self.columns {
            valid.fill(u64::MAX);
        }
        let to: Vec<[*mut u8; 2]> = self.columns.iter_mut().map(|column| [column.values.as_mut_ptr().cast(), column.valid.as_mut_ptr().cast()]).collect();
        let bytes = all.as_ptr();
        let mut results = Results { next: bytes, notes: self.notes.as_ptr() };
        // It stops after a batch of rows, or at the end of them, and all columns and notes have room for a batch. Nothing in the rows can lead it further than `SLACK` bytes behind them.
        let (count, next, notes) = unsafe {
            let count = (self.function)(bytes.add(range.start + self.at), bytes.add(range.end), rows.len().min(BATCH), to.as_ptr(), self.notes.as_mut_ptr(), &mut results);
            (count, results.next.offset_from_unsigned(bytes) - range.start, results.notes.offset_from_unsigned(self.notes.as_ptr()))
        };
        let start = self.at;
        self.unusual.extend(self.notes[..notes].iter().map(|note| Unusual { column: (note >> 48) as usize, row: (note >> 32) as usize & 0xffff, start: start + *note as u32 as usize }));
        self.at = next;
        if count < BATCH && next < range.len() {
            return Found::Broken(next);
        }
        self.count = count;
        Found::Batch
    }

    /// Forgets the rows, but keeps everything for the next ones.
    pub fn stop(&mut self) {
        (self.rows, self.at, self.count) = (None, 0, 0);
    }

    /// How many bytes it has for itself, without the rows.
    pub fn memory(&self) -> usize {
        8 * (self.columns.iter().map(|column| column.values.len() + column.valid.len()).sum::<usize>() + self.notes.len()) + self.long.capacity()
    }

    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    /// How many rows the batch has.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Those of the current batch.
    pub fn unusual(&self) -> &[Unusual] {
        &self.unusual
    }

    /// The rows from a place on, for something [unusual](Unusual) or [broken](Found::Broken).
    pub fn rest(&self, start: usize) -> &[u8] {
        self.rows.as_ref().map_or(&[], |rows| &rows.bytes()[start..])
    }

    /// For generated code. That's valid until the next batch.
    pub fn batch(&self, column: usize) -> ColumnBatch {
        let Column { values, valid } = &self.columns[column];
        ColumnBatch { values: values.as_ptr().cast(), valid: if valid.is_empty() { null() } else { valid.as_ptr().cast() } }
    }

    pub fn is_null(&self, column: usize, row: usize) -> bool {
        self.columns[column].valid.get(row / 64).is_some_and(|bits| bits >> (row % 64) & 1 == 0)
    }

    /// A value of a column with whole numbers, or the bits of a float.
    pub fn number(&self, column: usize, row: usize) -> i64 {
        let values = &self.columns[column].values;
        match self.shape.fields[column].kind.width() {
            4 => (values[row / 2] >> (row % 2 * 32)) as i32 as i64,
            8 => values[row] as i64,
            _ => panic!("the column has texts"),
        }
    }

    /// Replaces one of them. It has to fit.
    pub fn set_number(&mut self, column: usize, row: usize, number: i64) {
        let values = &mut self.columns[column].values;
        match self.shape.fields[column].kind.width() {
            4 => {
                let shift = row % 2 * 32;
                values[row / 2] = values[row / 2] & !((u32::MAX as u64) << shift) | (number as u32 as u64) << shift;
            }
            8 => values[row] = number as u64,
            _ => panic!("the column has texts"),
        }
    }

    /// Replaces values of columns that are stored like texts, given their columns, rows, and bytes. All of them have to come at once, because their bytes may move otherwise.
    pub fn set_bytes(&mut self, values: &[(usize, usize, Vec<u8>)]) {
        self.long = values.iter().flat_map(|(_, _, bytes)| bytes).copied().chain([0; TEXT_SLACK]).collect();
        let mut start = 0;
        for (column, row, bytes) in values {
            assert!(self.shape.fields[*column].kind.width() == 16 && *row < BATCH, "the column has numbers");
            let Bytes { first, rest } = Bytes::new(&self.long[start..start + bytes.len()]);
            self.columns[*column].values[2 * row..2 * row + 2].copy_from_slice(&[first, rest]);
            start += bytes.len();
        }
    }

    /// A value of a column that's stored like a text. It's empty for a null, and also if it's still [unusual](Self::unusual).
    pub fn bytes(&self, column: usize, row: usize) -> &[u8] {
        assert!(self.shape.fields[column].kind.width() == 16 && row < self.count, "the batch has no such text");
        if self.unusual.iter().any(|unusual| (unusual.column, unusual.row) == (column, row)) {
            return &[];
        }
        let texts = self.columns[column].values.as_ptr().cast::<Bytes>();
        // There's one for each row of the batch. The kernel has checked that all bytes are in the rows, or has written them after the values, and others are in `long`. All of these are still there.
        unsafe { (*texts.add(row)).bytes() }
    }

    /// If all of them were replaced.
    pub fn clear_unusual(&mut self) {
        self.unusual.clear();
    }
}
