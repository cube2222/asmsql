//! A whole file format with as little as possible: an example of how to write one, and a test that this is enough.
//!
//! Its files have a line with the names of the columns, and then rows of 64-bit numbers:
//!
//! ```text
//! a b\n | a of row 0 | b of row 0 | a of row 1 | b of row 1 | ...
//! ```
//!
//! The engine finds the files that a query names, fetches what the format asks for, and starts the threads. It also filters, sorts and joins, and adds columns such as `filename`. A format
//! only answers these questions, in the order in which they come up here:
//!
//! 1. What is it called? ([`FileFormat`])
//! 2. What does the engine have to know about a single file? ([`Opener`])
//! 3. What do some files look like as a table? ([`TableOpener`], and the [`schema`](Contents::schema) of [`Contents`])
//! 4. Which parts can threads read on their own, and which bytes do they need? ([`Contents::read`])
//! 5. Which rows are in such a part? ([`Reader`], and [`ReadBatch`] for up to 2,048 rows at once)
//!
//! With `read`, it also gets hints, such as conditions. A format can ignore them, and this one ignores all of them.

// What's still missing in the crate `extension`.
use super::{Contents, NewTable, TableFormat, TableOpener};
use crate::{
    Result,
    file_table::FileTable,
    from_file::FromFile,
    reader::{Helping, Own, Part, ReadWith, Reader, Reading},
    schedule::Fetch,
};
use extension::{
    BATCH, BoxFuture, ColumnBatch, Error, FileFormat, GivenOption, Names, OpenFile, Opener, ROWS_PER_STEP, ReadBatch, ReadMemory, Schema, Storage, Type, Values, WrongOption,
};
use futures_util::{StreamExt, stream};
use std::{future::ready, ops::Range, ptr::null, sync::Arc};

/// The format has nothing to remember, so this is also what opens files.
pub struct Tiny;

// 1. What is it called?

impl FileFormat for Tiny {
    /// So `FROM 'x.tiny'` and `FROM read_tiny('x')` work.
    fn names(&self) -> &'static Names {
        &Names { name: "tiny", endings: &["tiny"], can_be_compressed: false, functions: &["read_tiny"], options: &[] }
    }

    /// Nothing at the start of a file says that it's one of these.
    fn recognizes(&self, _start: &[u8]) -> bool {
        false
    }

    /// There are no options, so none can be wrong.
    fn check(&self, _options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        Ok(())
    }
}

impl TableFormat for Tiny {
    fn opener(&self, _table: &NewTable) -> Arc<dyn TableOpener> {
        Arc::new(Tiny)
    }
}

// 2. What does the engine have to know about a single file?

/// What's remembered about an open file.
#[derive(PartialEq)]
struct Header {
    names: Vec<String>,
    /// Where the rows start.
    len: usize,
}

/// The line with the names can't be longer than this.
const LONGEST_HEADER: u64 = 1000;

impl Header {
    /// How many bytes a row has.
    fn row(&self) -> usize {
        8 * self.names.len()
    }
}

impl Opener for Tiny {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<extension::Result<OpenFile>> {
        Box::pin(async move {
            let failed = |source| Error::Io { name: file.name(), source };
            let size = file.size().await.map_err(failed)?;
            let start = 0..size.min(LONGEST_HEADER);
            let buffer = vec![0; start.end as usize];
            let start = file.read(vec![(start, buffer)]).await.map_err(failed)?.remove(0);
            // Anybody can have made the file, so everything has to be checked that the code below relies on.
            let broken = |what: &str| Error::Unreadable(format!("{}: {what}", file.name()));
            let len = start.iter().position(|byte| *byte == b'\n').ok_or_else(|| broken("there's no line with the names of the columns"))?;
            let names = str::from_utf8(&start[..len]).map_err(|_| broken("the names of the columns aren't text"))?;
            let header = Header { names: names.split(' ').map(Into::into).collect(), len: len + 1 };
            if !(size as usize - header.len).is_multiple_of(header.row()) {
                return Err(broken("it ends within a row"));
            }
            Ok(OpenFile { file, size, content: Arc::new(header), again: None })
        })
    }
}

// 3. What do some files look like as a table?

impl TableOpener for Tiny {
    fn knows_columns(&self) -> bool {
        true
    }

    fn table(self: Arc<Self>, files: Vec<OpenFile>, _like: Option<Arc<dyn Contents>>) -> BoxFuture<Result<Arc<dyn Contents>>> {
        let table = TinyTable { files };
        let different = (1..table.files.len()).find(|file| table.header(*file).names != table.header(0).names);
        Box::pin(ready(match different {
            Some(file) => Err(Error::Unreadable(format!("{} has other columns than {}", table.files[file].file.name(), table.files[0].file.name())).into()),
            None => Ok(Arc::new(table) as _),
        }))
    }
}

struct TinyTable {
    /// At least one.
    files: Vec<OpenFile>,
}

impl TinyTable {
    fn header(&self, file: usize) -> &Header {
        self.files[file].content.downcast_ref().expect("`Tiny` has opened it")
    }
}

impl Contents for TinyTable {
    /// It doesn't know anything about the numbers in there, or how many there are.
    fn schema(&self) -> Schema {
        Schema::unknown(self.header(0).names.iter().map(|name| (name.clone(), Type::Int64)))
    }

    // 4. Which parts can threads read on their own, and which bytes do they need?

    /// Each file is a part, and needs all of its rows.
    fn read<'s>(self: Arc<Self>, _files: &FileTable, with: ReadWith<'s>) -> Reading<'s> {
        let part = |(number, OpenFile { file, size, .. }): (usize, &OpenFile)| {
            let rows = self.header(number).len as u64..*size;
            let fetch = Fetch { number: with.first + number, file: file.clone(), ranges: vec![rows], padding: 0, least: vec![] };
            (Part::new(number, fetch.number), fetch)
        };
        let parts: Vec<_> = self.files.iter().enumerate().map(part).collect();
        Reading::new(parts.len(), stream::iter(parts).boxed(), TinyReader { table: self }, &with)
    }
}

// 5. Which rows are in such a part?

struct TinyReader {
    table: Arc<TinyTable>,
}

impl Reader for TinyReader {
    fn run(&self, part: Part, _own: &mut Own, _memory: &ReadMemory, to: &mut FromFile, _helping: &Helping) -> Result<()> {
        let number = part.own.downcast_ref::<usize>().expect("`read` has put it there");
        let fetched = part.data.expect("the engine has fetched it");
        let row = self.table.header(part.file).row();
        to.start_morsel(*number);
        for (i, rows) in fetched.ranges[0].chunks(BATCH * row).enumerate() {
            // Only the columns that the query needs.
            let column = |number: usize| {
                let numbers = rows.chunks_exact(row).map(|row| i64::from_le_bytes(row[8 * number..][..8].try_into().unwrap()));
                // Generated code goes through whole steps, also at the end.
                numbers.chain([0; ROWS_PER_STEP]).collect()
            };
            let columns = to.columns().iter().map(|wanted| column(wanted.number)).collect();
            let rows = i * BATCH..i * BATCH + rows.len() / row;
            // SAFETY: each column has a number for all of these rows, and for one more step.
            unsafe { to.batch(&mut TinyBatch { columns, rows: rows.clone() }, rows)? };
        }
        to.end_morsel();
        Ok(())
    }
}

/// Up to 2,048 rows. The engine asks for a column once something needs it.
struct TinyBatch {
    /// In the order of what the query wants.
    columns: Vec<Vec<i64>>,
    /// Which rows of the file these are.
    rows: Range<usize>,
}

impl ReadBatch for TinyBatch {
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> extension::Result<Option<Values>> {
        // If only some rows are needed, it isn't faster to return just these.
        let all = ColumnBatch { values: self.columns[column].as_ptr().cast(), valid: null() };
        Ok(rows.is_none().then_some(Values::Rows(all)))
    }

    /// The numbers of the rows, which are different for each of them, and in their order.
    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>) {
        match rows {
            None => places.extend(self.rows.clone().map(|row| row as i64)),
            Some(rows) => places.extend(rows.iter().map(|row| (self.rows.start + *row as usize) as i64)),
        }
    }
}
