//! Just enough of the Parquet container format: footer, page headers, decompression and
//! definition levels. Values are left encoded for the kernels.

use crate::snappy::{self, Job};
use std::{fs::File, ops::Range, os::fd::AsRawFd, path::Path};

/// Extra readable bytes after every page, so kernels can load whole vectors at the end.
pub const PADDING: usize = 128;

/// A Thrift compact protocol value.
enum Thrift<'a> {
    Bool(bool),
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Thrift<'a>>),
    Struct(Vec<(i64, Thrift<'a>)>),
}

impl<'a> Thrift<'a> {
    fn get(&self, id: i64) -> Option<&Thrift<'a>> {
        let Thrift::Struct(fields) = self else { panic!("not a struct") };
        fields.iter().find(|(f, _)| *f == id).map(|(_, v)| v)
    }
    fn int(&self, id: i64) -> i64 {
        let Some(Thrift::Int(v)) = self.get(id) else { panic!("no int field {id}") };
        *v
    }
    fn list(&self, id: i64) -> &[Thrift<'a>] {
        let Some(Thrift::List(v)) = self.get(id) else { panic!("no list field {id}") };
        v
    }
}

pub struct Reader<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }
    pub fn byte(&mut self) -> u8 {
        self.pos += 1;
        self.data[self.pos - 1]
    }
    pub fn varint(&mut self) -> u64 {
        let (mut value, mut shift) = (0, 0);
        loop {
            let b = self.byte();
            value |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                return value;
            }
            shift += 7;
        }
    }
    pub fn zigzag(&mut self) -> i64 {
        let v = self.varint();
        (v >> 1) as i64 ^ -((v & 1) as i64)
    }
    pub fn bytes(&mut self, n: usize) -> &'a [u8] {
        self.pos += n;
        &self.data[self.pos - n..self.pos]
    }

    fn thrift_struct(&mut self) -> Thrift<'a> {
        let (mut fields, mut id) = (Vec::new(), 0);
        loop {
            let header = self.byte();
            if header == 0 {
                return Thrift::Struct(fields);
            }
            id = if header >> 4 == 0 { self.zigzag() } else { id + (header >> 4) as i64 };
            let value = match header & 15 {
                1 => Thrift::Bool(true),
                2 => Thrift::Bool(false),
                kind => self.thrift_value(kind),
            };
            fields.push((id, value));
        }
    }
    fn thrift_value(&mut self, kind: u8) -> Thrift<'a> {
        match kind {
            1 | 2 => Thrift::Bool(self.byte() == 1),
            3 => Thrift::Int(self.byte() as i8 as i64),
            4..=6 => Thrift::Int(self.zigzag()),
            7 | 8 => {
                let n = if kind == 7 { 8 } else { self.varint() as usize };
                Thrift::Bytes(self.bytes(n))
            }
            9 | 10 => {
                let header = self.byte();
                let n = if header >> 4 == 15 { self.varint() as usize } else { (header >> 4) as usize };
                Thrift::List((0..n).map(|_| self.thrift_value(header & 15)).collect())
            }
            12 => self.thrift_struct(),
            _ => panic!("unsupported Thrift type {kind}"),
        }
    }
}

struct Mmap {
    ptr: *mut libc::c_void,
    len: usize,
}

unsafe impl Send for Mmap {}
unsafe impl Sync for Mmap {}

impl Drop for Mmap {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

pub struct ParquetFile {
    map: Mmap,
    columns: Vec<String>,
    optional: Vec<bool>,
    pub row_groups: Vec<RowGroup>,
}

pub struct RowGroup {
    pub rows: usize,
    chunks: Vec<ChunkMeta>,
}

struct ChunkMeta {
    snappy: bool,
    range: Range<usize>,
}

impl ParquetFile {
    pub fn open(path: impl AsRef<Path>) -> Self {
        let file = File::open(path.as_ref()).unwrap_or_else(|e| panic!("{:?}: {e}", path.as_ref()));
        let len = file.metadata().unwrap().len() as usize;
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        let map = Mmap { ptr, len };
        let data = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };

        assert_eq!(&data[len - 4..], b"PAR1");
        let footer_len = u32::from_le_bytes(data[len - 8..len - 4].try_into().unwrap()) as usize;
        let meta = Reader::new(&data[len - 8 - footer_len..]).thrift_struct();

        let schema = &meta.list(2)[1..];
        let columns = schema.iter().map(|c| {
            let Some(Thrift::Bytes(name)) = c.get(4) else { panic!("column without a name") };
            String::from_utf8(name.to_vec()).unwrap()
        });
        let row_groups = meta.list(4).iter().map(|rg| RowGroup {
            rows: rg.int(3) as usize,
            chunks: rg.list(1).iter().map(|c| ChunkMeta::parse(c.get(3).unwrap())).collect(),
        });
        ParquetFile {
            columns: columns.collect(),
            optional: schema.iter().map(|c| c.int(3) == 1).collect(),
            row_groups: row_groups.collect(),
            map,
        }
    }

    pub fn column(&self, name: &str) -> usize {
        self.columns.iter().position(|c| c == name).unwrap_or_else(|| panic!("no column {name}"))
    }

    pub fn pages(&self, row_group: usize, column: usize) -> Pages<'_> {
        let chunk = &self.row_groups[row_group].chunks[column];
        let data = unsafe { std::slice::from_raw_parts(self.map.ptr as *const u8, self.map.len) };
        Pages {
            reader: Reader::new(&data[chunk.range.clone()]),
            snappy: chunk.snappy,
            optional: self.optional[column],
        }
    }
}

impl ChunkMeta {
    fn parse(meta: &Thrift) -> Self {
        let codec = meta.int(4);
        assert!(codec <= 1, "only uncompressed and Snappy are supported, got codec {codec}");
        let data_page = meta.int(9);
        let start = match meta.get(11) {
            Some(Thrift::Int(dictionary)) if *dictionary > 0 => data_page.min(*dictionary),
            _ => data_page,
        } as usize;
        ChunkMeta { snappy: codec == 1, range: start..start + meta.int(7) as usize }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Encoding {
    Plain,
    Dictionary,
    Delta,
}

#[derive(Clone, Copy)]
pub struct Page<'a> {
    pub is_dictionary: bool,
    pub encoding: Encoding,
    pub rows: usize,
    pub uncompressed_len: usize,
    data: &'a [u8],
    snappy: bool,
    /// V1 pages keep definition levels inside the compressed data, V2 pages in front of it.
    v2_levels: Option<usize>,
    optional: bool,
}

pub struct Pages<'a> {
    reader: Reader<'a>,
    snappy: bool,
    optional: bool,
}

impl<'a> Iterator for Pages<'a> {
    type Item = Page<'a>;

    fn next(&mut self) -> Option<Page<'a>> {
        if self.reader.pos == self.reader.data.len() {
            return None;
        }
        let header = self.reader.thrift_struct();
        let data = self.reader.bytes(header.int(3) as usize);
        let (kind, body, encoding_field) = match header.int(1) {
            0 => (0, header.get(5).unwrap(), 2),
            2 => (2, header.get(7).unwrap(), 2),
            3 => (3, header.get(8).unwrap(), 4),
            kind => panic!("unsupported page type {kind}"),
        };
        let encoding = match body.int(encoding_field) {
            _ if kind == 2 => Encoding::Plain,
            0 => Encoding::Plain,
            2 | 8 => Encoding::Dictionary,
            5 => Encoding::Delta,
            e => panic!("unsupported encoding {e}"),
        };
        let v2_uncompressed = kind == 3 && matches!(body.get(7), Some(Thrift::Bool(false)));
        Some(Page {
            is_dictionary: kind == 2,
            encoding,
            rows: body.int(1) as usize,
            uncompressed_len: header.int(2) as usize,
            data,
            snappy: self.snappy && !v2_uncompressed,
            v2_levels: (kind == 3).then(|| body.int(5) as usize),
            optional: self.optional && kind != 2,
        })
    }
}

impl<'a> Page<'a> {
    pub fn compressed_len(&self) -> usize {
        self.data.len()
    }

    pub fn is_snappy(&self) -> bool {
        self.snappy
    }

    /// The page's Snappy stream.
    pub fn snappy_body(&self) -> &'a [u8] {
        assert!(self.snappy);
        &self.data[self.v2_levels.unwrap_or(0)..]
    }

    /// Decompresses pages into `bufs`, which is extended as needed, and returns their encoded
    /// values. At least `PADDING` bytes after each returned slice are readable.
    ///
    /// Several pages at once are much faster per page. Similar ones should be neighbors.
    pub fn values_of<'b>(pages: &[Page], bufs: &'b mut Vec<Vec<u8>>) -> Vec<&'b [u8]> {
        if bufs.len() < pages.len() {
            bufs.resize(pages.len(), vec![]);
        }
        let mut jobs = Vec::with_capacity(pages.len());
        for (page, buf) in pages.iter().zip(bufs.iter_mut()) {
            let len = page.body_len();
            if buf.len() < len + PADDING {
                buf.resize(len + PADDING, 0);
            }
            if page.snappy {
                assert_eq!(snappy::header(page.snappy_body()).0, len);
                jobs.push(Job { data: page.snappy_body(), out: buf.as_mut_ptr() });
            } else {
                buf[..len].copy_from_slice(&page.data[page.v2_levels.unwrap_or(0)..]);
            }
        }
        snappy::decompress(&jobs);
        pages.iter().zip(bufs).map(|(page, buf)| page.check_levels(&buf[..page.body_len()])).collect()
    }

    fn body_len(&self) -> usize {
        self.uncompressed_len - self.v2_levels.unwrap_or(0)
    }

    /// Checks that there are no nulls, and returns what comes after the definition levels.
    fn check_levels<'b>(&self, body: &'b [u8]) -> &'b [u8] {
        if !self.optional {
            return body;
        }
        if let Some(n) = self.v2_levels {
            assert_no_nulls(&self.data[..n], self.rows);
            return body;
        }
        let n = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        assert_no_nulls(&body[4..4 + n], self.rows);
        &body[4 + n..]
    }
}

/// The prototype only has the null-free fast path. This checks that it applies.
fn assert_no_nulls(levels: &[u8], rows: usize) {
    let (mut r, mut seen) = (Reader::new(levels), 0);
    while seen < rows {
        let header = r.varint() as usize;
        if header & 1 == 0 {
            assert_eq!(r.byte(), 1, "nulls are not supported");
            seen += header >> 1;
        } else {
            for b in r.bytes(header >> 1) {
                let used = (rows - seen).min(8);
                assert_eq!(b.count_ones() as usize, used, "nulls are not supported");
                seen += used;
            }
        }
    }
}
