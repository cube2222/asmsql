//! Parquet can't say that all lists of a column have the same length. But programs that use Arrow, such as PyArrow, Polars and DataFusion, look for the schema that the columns had in there, and that
//! can. So a file with arrays has it as well, in the way of these programs: a [message](https://arrow.apache.org/docs/format/Columnar.html#encapsulated-message-format) in base64. That's a
//! [FlatBuffer](https://github.com/apache/arrow/blob/main/format/Schema.fbs), and [`extension::flat`] says what these look like. DuckDB doesn't look for it.

use super::schema::{Field, names};
use base64::prelude::{BASE64_STANDARD, Engine};
use compiler::{SmallInt, Type, UUID_LEN};

/// What it's called in the file.
pub const KEY: &str = "ARROW:schema";

/// The schema of these columns, if any of them has an array. `are_texts` is as in [`end`](super::schema::end).
pub fn schema(fields: &[Field], are_texts: &[bool]) -> Option<String> {
    if !fields.iter().any(|field| has_array(field.ty)) {
        return None;
    }
    let mut are_texts = are_texts.iter().copied();
    let fields = fields.iter().map(|Field { name, ty }| of_field(name, *ty, true, &mut are_texts)).collect();
    let schema = Table(vec![(1, Value::Tables(fields))]);
    const VERSION_5: i16 = 4;
    const SCHEMA: u8 = 1;
    let mut message = Table(vec![(0, Value::I16(VERSION_5)), (1, Value::U8(SCHEMA)), (2, Value::Table(schema))]).finish();
    message.resize(message.len().next_multiple_of(8), 0);
    Some(BASE64_STANDARD.encode([&[255; 4][..], &(message.len() as u32).to_le_bytes(), &message].concat()))
}

fn has_array(ty: Type) -> bool {
    match ty {
        Type::Array(_) => true,
        Type::List(of) => has_array(*of),
        Type::Map((key, value)) => has_array(*key) || has_array(*value),
        Type::Struct(of) => of.fields.iter().any(|(_, ty)| has_array(*ty)),
        _ => false,
    }
}

fn of_field(name: &str, ty: Type, is_optional: bool, are_texts: &mut impl Iterator<Item = bool>) -> Table {
    let mut inner = |name: &str, ty: Type, is_optional: bool| of_field(name, ty, is_optional, are_texts);
    let (kind, details, children) = match ty {
        Type::List(of) => (12, vec![], vec![inner("element", *of, true)]),
        Type::Array((of, len)) => (16, vec![(0, Value::I32(*len as i32))], vec![inner("element", *of, true)]),
        Type::Struct(of) => (13, vec![], names(of).map(|(name, ty)| inner(&name, ty, true)).collect()),
        Type::Map((key, value)) => {
            let entry = vec![inner("key", *key, false), inner("value", *value, true)];
            (17, vec![], vec![field("key_value", 13, vec![], entry, false)])
        }
        _ => {
            let (kind, details) = of_value(ty, are_texts.next().expect("there's one for each column"));
            (kind, details, vec![])
        }
    };
    let mut field = field(name, kind, details, children, is_optional);
    if ty == Type::Uuid {
        // These are 16 bytes with a name. The second entry would have more about the type.
        let entry = |key: &str, value: &str| Table(vec![(0, Value::Text(key.into())), (1, Value::Text(value.into()))]);
        field.0.push((6, Value::Tables(vec![entry("ARROW:extension:name", "arrow.uuid"), entry("ARROW:extension:metadata", "")])));
    }
    field
}

fn field(name: &str, kind: u8, details: Vec<(usize, Value)>, children: Vec<Table>, is_optional: bool) -> Table {
    Table(vec![(0, Value::Text(name.into())), (1, Value::U8(is_optional as u8)), (2, Value::U8(kind)), (3, Value::Table(Table(details))), (5, Value::Tables(children))])
}

/// The number of a type in Arrow, and its details.
fn of_value(ty: Type, is_text: bool) -> (u8, Vec<(usize, Value)>) {
    let [micros, nanos] = [2, 3];
    let integer = |bits: i32, is_signed: bool| (2, vec![(0, Value::I32(bits)), (1, Value::U8(is_signed as u8))]);
    let time = |unit: i16| (9, vec![(0, Value::I16(unit)), (1, Value::I32(64))]);
    let timestamp = |unit: i16| (10, vec![(0, Value::I16(unit))]);
    let in_utc = |unit: i16| (10, vec![(0, Value::I16(unit)), (1, Value::Text("UTC".into()))]);
    match ty {
        Type::Boolean => (6, vec![]),
        Type::Small(small) => integer(
            match small {
                SmallInt::Int8 | SmallInt::UInt8 => 8,
                SmallInt::Int16 | SmallInt::UInt16 => 16,
                SmallInt::UInt32 => 32,
            },
            small.is_signed(),
        ),
        Type::Int32 => integer(32, true),
        Type::Int64 => integer(64, true),
        Type::UInt64 => integer(64, false),
        Type::Float32 => (3, vec![(0, Value::I16(1))]),
        Type::Float64 => (3, vec![(0, Value::I16(2))]),
        Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } => (7, vec![(0, Value::I32(digits as i32)), (1, Value::I32(scale as i32)), (2, Value::I32(128))]),
        Type::Text | Type::Json if is_text => (5, vec![]),
        Type::Text | Type::Json | Type::Blob => (4, vec![]),
        Type::Uuid => (15, vec![(0, Value::I32(UUID_LEN as i32))]),
        // In days.
        Type::Date => (8, vec![(0, Value::I16(0))]),
        Type::Time => time(micros),
        Type::TimeNs => time(nanos),
        Type::Timestamp => timestamp(micros),
        Type::TimestampNs => timestamp(nanos),
        Type::TimestampTz(_) => in_utc(micros),
        Type::TimestampTzNs(_) => in_utc(nanos),
        // In days and milliseconds. Arrow also has one with months, but DataFusion can't read that from Parquet.
        Type::Interval(_) => (11, vec![(0, Value::I16(1))]),
        Type::List(_) | Type::Array(_) | Type::Struct(_) | Type::Map(_) => unreachable!("they have other types in them"),
    }
}

/// A table of a FlatBuffer: the numbers of its fields, in order, and what's in them.
struct Table(Vec<(usize, Value)>);

enum Value {
    U8(u8),
    I16(i16),
    I32(i32),
    // These come after the table, which only says where.
    Text(String),
    Table(Table),
    Tables(Vec<Table>),
}

impl Table {
    /// A buffer that's about it.
    fn finish(self) -> Vec<u8> {
        let mut out = vec![0; 4];
        refer(&mut out, 0, |out| self.write(out));
        out
    }

    /// Adds it to the end, and returns where it starts.
    fn write(self, out: &mut Vec<u8>) -> usize {
        let description = out.len().next_multiple_of(2);
        let fields = self.0.last().map_or(0, |(number, _)| number + 1);
        out.resize(description + 4 + 2 * fields, 0);
        out.resize(out.len().next_multiple_of(4), 0);
        let start = out.len();
        out.extend(((start - description) as i32).to_le_bytes());
        let mut later = vec![];
        for (number, value) in self.0 {
            let bytes = match &value {
                Value::U8(value) => value.to_le_bytes().to_vec(),
                Value::I16(value) => value.to_le_bytes().to_vec(),
                Value::I32(value) => value.to_le_bytes().to_vec(),
                Value::Text(_) | Value::Table(_) | Value::Tables(_) => vec![0; 4],
            };
            let at = out.len().next_multiple_of(bytes.len());
            out.resize(at, 0);
            out.extend(bytes);
            set(out, description + 4 + 2 * number, ((at - start) as u16).to_le_bytes());
            later.push((at, value));
        }
        let size = (out.len() - start) as u16;
        set(out, description, ((4 + 2 * fields) as u16).to_le_bytes());
        set(out, description + 2, size.to_le_bytes());
        for (at, value) in later {
            match value {
                Value::U8(_) | Value::I16(_) | Value::I32(_) => {}
                Value::Table(table) => refer(out, at, |out| table.write(out)),
                Value::Text(text) => refer(out, at, |out| {
                    let start = list(out, text.len());
                    out.extend([text.as_bytes(), &[0]].concat());
                    start
                }),
                Value::Tables(tables) => refer(out, at, |out| {
                    let start = list(out, tables.len());
                    out.resize(out.len() + 4 * tables.len(), 0);
                    tables.into_iter().enumerate().for_each(|(number, table)| refer(out, start + 4 + 4 * number, |out| table.write(out)));
                    start
                }),
            }
        }
        start
    }
}

fn set<const N: usize>(out: &mut [u8], at: usize, bytes: [u8; N]) {
    out[at..at + N].copy_from_slice(&bytes);
}

/// Writes something, and where that is.
fn refer(out: &mut Vec<u8>, at: usize, write: impl FnOnce(&mut Vec<u8>) -> usize) {
    let start = write(out);
    set(out, at, ((start - at) as u32).to_le_bytes());
}

/// Starts a list with so many values, or a text with so many bytes, and returns where.
fn list(out: &mut Vec<u8>, len: usize) -> usize {
    let start = out.len().next_multiple_of(4);
    out.resize(start, 0);
    out.extend((len as u32).to_le_bytes());
    start
}
