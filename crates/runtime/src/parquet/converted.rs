//! Files where a column has another type than in the first one. When such a file is read, there's a cast between its columns and everything else, which only knows the types of the
//! table. It's generated once for all files with the same types, and works like a [side of a union](crate::union).

use super::{InFile, ParquetTable, is_large};
use crate::{
    Error,
    batch::TextKernels,
    limit::QueryMemory,
    union::Shared,
};
use compiler::{Column, Facts, Scan, Side, SideScan, Type};
use std::sync::{Arc, Mutex};

/// The number of a column, with its types in the file and in the table.
type Other = (usize, Type, Type);

/// The casts that a scan needs.
pub(crate) struct Casts<'a> {
    pub scan: &'a Scan,
    /// What's known about the columns in all files that the scan reads, also if a table only has some of them.
    facts: &'a (dyn Fn() -> Facts + Sync),
    memory: &'a QueryMemory,
    all: Mutex<Vec<Arc<Cast<'a>>>>,
}

pub struct Cast<'a> {
    pub others: Vec<Other>,
    // These use the side, so they come before it.
    pub shared: Shared<'a>,
    pub kernels: TextKernels<'a>,
    _side: Box<SideScan>,
}

impl<'a> Casts<'a> {
    pub fn new(scan: &'a Scan, facts: &'a (dyn Fn() -> Facts + Sync), memory: &'a QueryMemory) -> Self {
        Casts { scan, facts, memory, all: Mutex::default() }
    }

    /// What a file needs. `None` if it has the types of the table.
    pub fn of_file(&self, table: &ParquetTable, file: usize) -> Option<Arc<Cast<'a>>> {
        let mut others: Vec<Other> = vec![];
        for column in &self.scan.columns {
            if let Some(of_table) = table.columns.get(column.number)
                && let InFile::Converted { from, to, .. } = &of_table.files[file]
                && !others.iter().any(|(number, ..)| *number == column.number)
            {
                others.push((column.number, *from, *to));
            }
        }
        if others.is_empty() {
            return None;
        }
        let mut all = self.all.lock().unwrap();
        if let Some(cast) = all.iter().find(|cast| cast.others == others) {
            return Some(cast.clone());
        }
        let mut facts = (self.facts)();
        for (number, column) in facts.columns.iter_mut().enumerate() {
            let is_large = is_large(column.ty, self.scan.columns.iter().filter(|column| column.number == number));
            if let (Type::Decimal { digits, scale }, true) = (column.ty, is_large) {
                *column = Column::any(Type::LargeDecimal { digits, scale }, true);
            }
        }
        let side = Box::new(SideScan::new(self.scan, &Side::of_file(&facts, &others)));
        // It never moves, and is only dropped after the others.
        let lasting: &'a SideScan = unsafe { &*(&raw const *side) };
        let cast = Cast { others, shared: Shared::new(lasting, self.scan, self.memory), kernels: TextKernels::new(&lasting.scan.columns, self.memory), _side: side };
        all.push(Arc::new(cast));
        all.last().cloned()
    }
}

impl Cast<'_> {
    /// An error in one of the scanned columns. If it's about a value that can't be cast, this says why that's needed.
    pub fn explained(&self, scan: &Scan, table: &ParquetTable, file: usize, column: usize, error: Error) -> Error {
        let number = scan.columns[column].number;
        match (self.others.iter().find(|(other, ..)| *other == number), error) {
            (Some((_, from, to)), Error::Compiler(error)) if error.is_about_row() => {
                let (name, file) = (&table.columns[number].name, table.files[file].name());
                let what = match error {
                    compiler::Error::NotConverted(what) => format!("converting {what} isn't possible"),
                    compiler::Error::OutOfRange => "not all of its values fit".into(),
                    other => other.to_string(),
                };
                Error::File(format!("column `{name}` is {to} in {}, and {from} in {file}, but {what}. {ADVICE}", table.first))
            }
            (_, error) => error,
        }
    }
}

pub const ADVICE: &str = "A filter about `filename` can leave out files like that";
