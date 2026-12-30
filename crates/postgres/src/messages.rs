//! What a message has in it. The [format](https://www.postgresql.org/docs/18/protocol-message-formats.html) is always one byte for its kind, four for its length, and then some fields.

use crate::{Error, Result, ServerError, error::broken};

/// Before the fields.
pub const HEADER: usize = 5;

/// Goes through the fields of a message.
pub struct Fields<'a>(pub &'a [u8]);

impl<'a> Fields<'a> {
    pub fn bytes(&mut self, count: usize) -> Result<&'a [u8]> {
        let Some((bytes, rest)) = self.0.split_at_checked(count) else { return broken("a message ends too early") };
        self.0 = rest;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.bytes(N)?.try_into().expect("there are as many"))
    }

    pub fn byte(&mut self) -> Result<u8> {
        self.array::<1>().map(|[byte]| byte)
    }

    pub fn int16(&mut self) -> Result<i16> {
        self.array().map(i16::from_be_bytes)
    }

    pub fn int32(&mut self) -> Result<i32> {
        self.array().map(i32::from_be_bytes)
    }

    /// Up to the next zero. Names are in the encoding of the database until we're logged in, so not all of them are valid.
    pub fn text(&mut self) -> Result<String> {
        let Some(end) = self.0.iter().position(|byte| *byte == 0) else { return broken("a text in a message has no end") };
        let text = String::from_utf8_lossy(&self.0[..end]).into_owned();
        self.0 = &self.0[end + 1..];
        Ok(text)
    }

    pub fn end(self) -> Result<()> {
        if self.0.is_empty() { Ok(()) } else { broken("a message is longer than what's in it") }
    }
}

/// Adds a message. `fields` adds what's in it.
pub fn write(to: &mut Vec<u8>, kind: u8, fields: impl FnOnce(&mut Vec<u8>)) {
    to.push(kind);
    write_without_kind(to, fields);
}

/// The same for the first message, which has no kind.
pub fn write_without_kind(to: &mut Vec<u8>, fields: impl FnOnce(&mut Vec<u8>)) {
    let start = to.len();
    to.extend([0; 4]);
    fields(to);
    let len = i32::try_from(to.len() - start).expect("no message of ours has 2 GB");
    to[start..start + 4].copy_from_slice(&len.to_be_bytes());
}

/// Adds a text with the zero after it. There can't be one within it.
pub fn write_text(to: &mut Vec<u8>, text: &[u8]) {
    debug_assert!(!text.contains(&0));
    to.extend(text);
    to.push(0);
}

pub fn server_error(mut fields: Fields) -> Result<ServerError> {
    let mut error = ServerError::default();
    loop {
        let kind = fields.byte()?;
        if kind == 0 {
            fields.end()?;
            return Ok(error);
        }
        let text = fields.text()?;
        match kind {
            // The first one is in the language of the server, and older ones only have that.
            b'S' if error.severity.is_empty() => error.severity = text,
            b'V' => error.severity = text,
            b'C' => error.code = text,
            b'M' => error.message = text,
            b'D' => error.detail = Some(text),
            b'H' => error.hint = Some(text),
            b'P' => error.position = text.parse().ok(),
            b'W' => error.context = Some(text),
            b's' => error.schema = Some(text),
            b't' => error.table = Some(text),
            b'c' => error.column = Some(text),
            b'd' => error.data_type = Some(text),
            b'n' => error.constraint = Some(text),
            _ => {}
        }
    }
}

/// How something is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    /// As `psql` shows it.
    Text,
    /// Such as 4 bytes for an `integer`, with the most significant one first.
    #[default]
    Binary,
}

/// A column of a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// The number of its type in `pg_type`.
    pub ty: u32,
    /// Something more about the type, such as the digits of a `numeric`. -1 if there's nothing.
    pub modifier: i32,
    /// Where it comes from: the number of the table in `pg_class`, and that of the column in there. Both are 0 if it's calculated.
    pub table: u32,
    pub number: i16,
    pub format: Format,
}

pub fn columns(mut fields: Fields) -> Result<Vec<Column>> {
    let count = fields.int16()?;
    let Ok(count) = usize::try_from(count) else { return broken("a result has a negative number of columns") };
    let mut columns = vec![];
    for _ in 0..count {
        let (name, table, number, ty) = (fields.text()?, fields.int32()? as u32, fields.int16()?, fields.int32()? as u32);
        let (_, modifier) = (fields.int16()?, fields.int32()?);
        let format = match fields.int16()? {
            0 => Format::Text,
            1 => Format::Binary,
            _ => return broken("a column has a format that doesn't exist"),
        };
        columns.push(Column { name, ty, modifier, table, number, format });
    }
    fields.end()?;
    Ok(columns)
}

/// The kind of a message, and how many bytes it has with everything. `None` if its start hasn't arrived yet.
pub fn header(bytes: &[u8]) -> Result<Option<(u8, usize)>> {
    let Some((header, _)) = bytes.split_first_chunk::<HEADER>() else { return Ok(None) };
    let [kind, len @ ..] = *header;
    match usize::try_from(i32::from_be_bytes(len)) {
        // The length counts itself.
        Ok(len) if len >= 4 => Ok(Some((kind, len + 1))),
        _ => Err(Error::Broken("the length of a message is wrong".into())),
    }
}
