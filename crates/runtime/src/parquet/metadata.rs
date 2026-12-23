//! Footers and page headers.

use super::thrift::{Reader, Struct, Value};
use crate::{ColumnType, Error, Result};
use std::ops::Range;

/// What the footer says about a file.
pub struct Metadata {
    pub columns: Vec<FileColumn>,
    pub row_groups: Vec<RowGroup>,
}

pub struct FileColumn {
    pub name: String,
    /// `None` if we can't read it.
    pub ty: Option<ColumnType>,
    pub optional: bool,
    /// Its number among all columns with values, which includes nested ones.
    pub leaf: usize,
}

pub struct RowGroup {
    pub rows: usize,
    chunks: Vec<Chunk>,
}

struct Chunk {
    codec: i64,
    range: Range<u64>,
}

/// The end of a file: the footer's length, and a magic number.
pub const TAIL: usize = 8;

/// The length of the footer, given the last bytes of the file.
pub fn footer_len(tail: &[u8]) -> Result<usize> {
    match tail {
        [a, b, c, d, b'P', b'A', b'R', b'1'] => Ok(u32::from_le_bytes([*a, *b, *c, *d]) as usize),
        _ => Err(Error::File("not a Parquet file".into())),
    }
}

impl Metadata {
    pub fn parse(footer: &[u8]) -> Self {
        let footer = Reader::new(footer).structure();
        let elements: Vec<&Struct> = footer.structures(2).collect();
        let mut columns = vec![];
        let (mut at, mut leaf) = (1, 0);
        for _ in 0..elements[0].int(5) {
            let element = elements[at];
            let leaves = skip_element(&elements, &mut at);
            columns.push(FileColumn {
                name: element.string(4),
                ty: column_type(element),
                optional: element.optional_int(3) == Some(1),
                leaf,
            });
            leaf += leaves;
        }
        // Some writers write row groups without rows, whose offsets don't mean anything.
        let row_groups = footer.structures(4).filter(|group| group.int(3) > 0).map(|group| RowGroup {
            rows: group.int(3) as usize,
            chunks: group.structures(1).map(|c| Chunk::parse(c.structure(3))).collect(),
        });
        Metadata { columns, row_groups: row_groups.collect() }
    }
}

/// Moves past an element with everything nested in it, and returns how many columns that was.
fn skip_element(elements: &[&Struct], at: &mut usize) -> usize {
    let children = elements[*at].optional_int(5).unwrap_or(0);
    *at += 1;
    if children == 0 { 1 } else { (0..children).map(|_| skip_element(elements, at)).sum() }
}

fn column_type(element: &Struct) -> Option<ColumnType> {
    let nested = element.optional_int(5).unwrap_or(0) > 0;
    let repeated = element.optional_int(3) == Some(2);
    if nested || repeated {
        return None;
    }
    let ty = match element.optional_int(1)? {
        1 => ColumnType::Int32,
        2 => ColumnType::Int64,
        _ => return None,
    };
    match element.optional_int(6) {
        // Signed integers, and unsigned ones that are small enough to fit.
        Some(11 | 12 | 15..=18) => Some(ty),
        Some(_) => None,
        // Some newer types, such as timestamps in nanoseconds, only have a logical type.
        None => element.get(10).is_none().then_some(ty),
    }
}

impl Chunk {
    fn parse(meta: &Struct) -> Self {
        let data = meta.int(9);
        // Some writers set the dictionary's offset to 0 if there is none.
        let dictionary = meta.optional_int(11).filter(|offset| *offset > 0);
        let start = dictionary.map_or(data, |d| d.min(data)) as u64;
        Chunk { codec: meta.int(4), range: start..start + meta.int(7) as u64 }
    }
}

impl RowGroup {
    /// Where the pages of a column are in the file.
    pub fn range(&self, leaf: usize) -> Range<u64> {
        self.chunks[leaf].range.clone()
    }

    /// The pages of a column, given the bytes in its range.
    pub fn pages<'a>(&self, leaf: usize, data: &'a [u8]) -> Result<Vec<Page<'a>>> {
        let snappy = match self.chunks[leaf].codec {
            0 => false,
            1 => true,
            codec => return Err(Error::File(format!("compression codec {codec} is not supported"))),
        };
        let mut reader = Reader::new(data);
        let mut pages = vec![];
        while !reader.is_empty() {
            pages.extend(Page::parse(&mut reader, snappy)?);
        }
        Ok(pages)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Encoding {
    Plain,
    Dictionary,
    Delta,
}

pub struct Page<'a> {
    pub kind: PageKind<'a>,
    /// The number of values in a dictionary, or rows including nulls in a data page.
    pub values: usize,
    /// What's left after `kind`.
    pub data: &'a [u8],
    pub snappy: bool,
    pub uncompressed_len: usize,
}

#[derive(Clone, Copy)]
pub enum PageKind<'a> {
    Dictionary,
    /// The definition levels are at the start of the data, if the column is optional.
    V1(Encoding),
    /// The definition levels are separate and never compressed.
    V2(Encoding, &'a [u8]),
}

impl<'a> Page<'a> {
    /// Reads the next page. Returns `None` for kinds that readers may ignore.
    fn parse(reader: &mut Reader<'a>, snappy: bool) -> Result<Option<Self>> {
        let header = reader.structure();
        let data = reader.bytes(header.int(3) as usize);
        let uncompressed_len = header.int(2) as usize;
        let page = |kind, body: &Struct| Page { kind, values: body.int(1) as usize, data, snappy, uncompressed_len };
        Ok(Some(match header.int(1) {
            0 => {
                let body = header.structure(5);
                if body.int(3) != 3 {
                    return Err(Error::File("the old encoding of definition levels is not supported".into()));
                }
                page(PageKind::V1(encoding(body.int(2))?), body)
            }
            2 => page(PageKind::Dictionary, header.structure(7)),
            3 => {
                let body = header.structure(8);
                let (levels, data) = data.split_at(body.int(5) as usize);
                let snappy = snappy && !matches!(body.get(7), Some(Value::Bool(false)));
                let kind = PageKind::V2(encoding(body.int(4))?, levels);
                Page { data, snappy, uncompressed_len: uncompressed_len - levels.len(), ..page(kind, body) }
            }
            _ => return Ok(None),
        }))
    }
}

fn encoding(number: i64) -> Result<Encoding> {
    match number {
        0 => Ok(Encoding::Plain),
        2 | 8 => Ok(Encoding::Dictionary),
        5 => Ok(Encoding::Delta),
        other => Err(Error::File(format!("encoding {other} is not supported for integers"))),
    }
}
