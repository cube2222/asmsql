//! Parquet can't say that all lists of a column have the same length. But files from programs that use Arrow come with the schema that the columns had there, and that can. So do ours if they have an
//! array in them. It's a [message](https://arrow.apache.org/docs/format/Columnar.html#encapsulated-message-format) in base64.

use super::metadata::{ColumnContent, FileColumn};
use base64::prelude::{BASE64_STANDARD, Engine};
use extension::{Type, catch, flat::{Table, Vector}};

/// What it's called in a file.
pub const NAME: &[u8] = b"ARROW:schema";

/// The numbers and types of all columns with values that have an array in them. Nobody relies on this, so if the schema is broken or about something else, they are lists.
pub fn arrays(columns: &[FileColumn], schema: &[u8]) -> Vec<(usize, Type)> {
    // Most files have none, and then there's no need to look.
    if !columns.iter().flat_map(FileColumn::leaves).any(|leaf| has_list_of_floats(leaf.declared)) {
        return vec![];
    }
    let mut all = vec![];
    let found = catch(|| {
        let message = BASE64_STANDARD.decode(schema).unwrap_or_default();
        // Its length comes first, and since 2019, four bytes before that.
        let start = if message.starts_with(&[255; 4]) { 8 } else { 4 };
        if let Some(schema) = message.get(start..).and_then(|message| Table::root(message).table(2)) {
            of_columns(columns, schema.vector(1), 0, &mut all);
        }
        Ok(())
    });
    if found.is_ok() { all } else { vec![] }
}

fn has_list_of_floats(ty: Type) -> bool {
    if let Type::List(of) = ty { of.is_float() || has_list_of_floats(*of) } else { false }
}

/// `outside` is how many lists they are in.
fn of_columns(columns: &[FileColumn], fields: Vector, outside: usize, all: &mut Vec<(usize, Type)>) {
    if fields.len != columns.len() {
        return;
    }
    for (column, field) in columns.iter().zip(fields.tables()) {
        match &column.content {
            Ok(ColumnContent::Values(leaf)) => {
                let ty = with_arrays(leaf.declared, outside, field);
                if ty != leaf.declared {
                    all.push((leaf.number, ty));
                }
            }
            Ok(ColumnContent::Struct { is_there, fields }) => {
                let lists = is_there.lists.len();
                of_columns(fields, children(in_lists(field, lists - outside)), lists, all);
            }
            // Keys and values are in a struct.
            Ok(ColumnContent::Map { lists, entries }) => of_columns(entries, children(children(in_lists(field, lists - outside)).table(0)), lists + 1, all),
            Err(_) => {}
        }
    }
}

fn children(field: Table) -> Vector {
    field.vector(5)
}

/// What's in so many lists.
fn in_lists(field: Table, lists: usize) -> Table {
    (0..lists).fold(field, |field, _| children(field).table(0))
}

/// The same type with arrays for the lists that have a fixed length. The field is what's in the first `outside` lists.
fn with_arrays(ty: Type, outside: usize, field: Table) -> Type {
    const WITH_FIXED_LENGTH: u8 = 16;
    match ty {
        Type::List(of) if outside > 0 => Type::list(with_arrays(*of, outside - 1, field)),
        Type::List(of) if of.is_float() && field.u8(2) == WITH_FIXED_LENGTH => Type::list_of_length(*of, field.table(3).map_or(0, |ty| ty.u32(0) as usize)),
        Type::List(of) => Type::list(with_arrays(*of, 0, children(field).table(0))),
        _ => ty,
    }
}
