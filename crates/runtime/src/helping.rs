//! Tables that do a part of the work themselves, such as those on a server. What's asked for is up to the [planner](CanHelp), and this only connects it with the tables.

use crate::{FileTable, Table};
use compiler::{CanHelp, MadeTable, Source};
use extension::{FirstRows, Grouping, Hints};
use std::{fmt, sync::{Arc, Mutex}};

/// What tables of a statement make, which are tables as well. Their numbers come after those of the statement.
#[derive(Clone, Default)]
pub struct MadeTables(Arc<Mutex<Vec<(Arc<Table>, String)>>>);

impl MadeTables {
    /// How to ask a table of a statement that has so many. Only those that aren't made of files can do anything themselves.
    pub fn of(&self, table: &Arc<Table>, name: &str, tables: usize, explains: bool) -> Option<Arc<dyn CanHelp>> {
        let is_possible = matches!(&**table, Table::Files(table) if !table.has_files);
        is_possible.then(|| Arc::new(Asking { table: table.clone(), name: name.into(), tables, explains, made: self.clone() }) as Arc<dyn CanHelp>)
    }

    pub fn table(&self, number: usize) -> Arc<Table> {
        self.0.lock().unwrap()[number].0.clone()
    }

    pub fn name(&self, number: usize) -> String {
        self.0.lock().unwrap()[number].1.clone()
    }
}

struct Asking {
    table: Arc<Table>,
    name: String,
    tables: usize,
    /// Whether anybody wants to know what the columns are called.
    explains: bool,
    made: MadeTables,
}

impl Asking {
    fn table(&self) -> &FileTable {
        let Table::Files(table) = &*self.table else { unreachable!("it's only for these") };
        table
    }
}

impl Asking {
    fn add(&self, made: FileTable, what: &str) -> MadeTable {
        let (made, name): (Table, String) = (made.into(), format!("{what} {}", self.name));
        let source: Source = made.source(name.clone());
        let source = if self.explains { source.with_columns(&made.schema()) } else { source };
        let mut all = self.made.0.lock().unwrap();
        let of_table = MadeTable { number: self.tables + all.len(), source, facts: made.facts() };
        all.push((Arc::new(made), name));
        of_table
    }
}

impl fmt::Debug for Asking {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl CanHelp for Asking {
    fn different(&self, column: usize) -> Option<f64> {
        self.table().different(column)
    }

    fn is_exact(&self, conditions: &Hints) -> bool {
        self.table().is_exact(conditions)
    }

    fn grouped(&self, wanted: &Grouping) -> Option<MadeTable> {
        Some(self.add(self.table().grouped(wanted)?, "groups of"))
    }

    fn first_rows(&self, wanted: &FirstRows) -> Option<MadeTable> {
        Some(self.add(self.table().first_rows(wanted)?, "first rows of"))
    }
}
