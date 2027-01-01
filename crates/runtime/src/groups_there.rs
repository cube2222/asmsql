//! Tables that make groups of their own rows, such as those on a server. What's asked for is up to the [planner](MakesGroups), and this only connects it with the tables.

use crate::Table;
use compiler::{GroupsOfTable, MakesGroups, Source};
use extension::{Grouping, Hints};
use std::{fmt, sync::{Arc, Mutex}};

/// The groups that tables of a statement make, which are tables as well. Their numbers come after those of the statement.
#[derive(Clone, Default)]
pub struct TablesOfGroups(Arc<Mutex<Vec<(Arc<Table>, String)>>>);

impl TablesOfGroups {
    /// How to ask a table of a statement that has so many. Only those that aren't made of files could have any.
    pub fn of(&self, table: &Arc<Table>, name: &str, tables: usize, explains: bool) -> Option<Arc<dyn MakesGroups>> {
        let is_possible = matches!(&**table, Table::Files(table) if !table.has_files);
        is_possible.then(|| Arc::new(Asking { table: table.clone(), name: format!("groups of {name}"), tables, explains, groups: self.clone() }) as Arc<dyn MakesGroups>)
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
    groups: TablesOfGroups,
}

impl Asking {
    fn table(&self) -> &crate::FileTable {
        let Table::Files(table) = &*self.table else { unreachable!("it's only for these") };
        table
    }
}

impl fmt::Debug for Asking {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl MakesGroups for Asking {
    fn different(&self, column: usize) -> Option<f64> {
        self.table().different(column)
    }

    fn is_exact(&self, conditions: &Hints) -> bool {
        self.table().is_exact(conditions)
    }

    fn grouped(&self, wanted: &Grouping) -> Option<GroupsOfTable> {
        let made: Table = self.table().grouped(wanted)?.into();
        let source: Source = made.source(self.name.clone());
        let source = if self.explains { source.with_columns(&made.schema()) } else { source };
        let mut groups = self.groups.0.lock().unwrap();
        let of_table = GroupsOfTable { number: self.tables + groups.len(), source, facts: made.facts() };
        groups.push((Arc::new(made), self.name.clone()));
        Some(of_table)
    }
}
