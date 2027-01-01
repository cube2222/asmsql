//! What several tests need: files in memory, and counting how much of it is used.

use extension::{BoxFuture, Bytes, ColumnBatch, Dictionary, End, Error, Memory, ROWS_PER_STEP, Result, Storage, TextValues, Texts, Type, Values, Zone};
use std::{
    io,
    ops::Range,
    path::PathBuf,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    task::{Context, Poll, Waker},
};
use vortex::VortexFile;

/// The bytes of a file. Every part of it gets a buffer of its own.
pub struct InMemory(pub Arc<Vec<u8>>);

impl InMemory {
    pub fn open(bytes: Vec<u8>) -> Result<VortexFile> {
        block_on(VortexFile::open(Arc::new(InMemory(Arc::new(bytes))), Zone::utc()))
    }
}

impl Storage for InMemory {
    fn name(&self) -> String {
        "x.vortex".into()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let end = End { size: self.0.len() as u64, bytes: self.0[self.0.len().saturating_sub(len)..].to_vec().into() };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let file = self.0.clone();
        Box::pin(async move {
            for (range, buffer) in &mut ranges {
                let bytes = file.get(range.start as usize..range.end as usize).ok_or(io::ErrorKind::UnexpectedEof)?;
                buffer[..bytes.len()].copy_from_slice(bytes);
            }
            Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect())
        })
    }
}

/// Nothing here ever waits.
pub fn block_on<T>(future: impl Future<Output = T>) -> T {
    let Poll::Ready(result) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else { panic!("there's nothing to wait for") };
    result
}

/// Memory with a limit.
pub struct Limited {
    pub used: AtomicUsize,
    pub most: usize,
}

impl Limited {
    pub fn new(most: usize) -> Self {
        Limited { used: AtomicUsize::new(0), most }
    }
}

impl Memory for Limited {
    fn take(&self, bytes: usize) -> Result<()> {
        let used = self.used.fetch_add(bytes, Relaxed) + bytes;
        if used > self.most {
            self.used.fetch_sub(bytes, Relaxed);
            return Err(Error::QueryMemory(self.most));
        }
        Ok(())
    }

    fn give_back(&self, bytes: usize) {
        self.used.fetch_sub(bytes, Relaxed);
    }
}

/// A value for each row.
pub struct InRows {
    pub batch: ColumnBatch,
    _texts: Vec<Bytes>,
}

/// The same values, also if they are codes, which are looked up here. Everything about these is checked that generated code relies on.
pub fn in_rows(values: Values, count: usize) -> InRows {
    let Texts { values: TextValues::Codes(codes, Dictionary { entries, count: entry_count, .. }), count: found, rows, valid } = (match values {
        Values::Rows(batch) => return InRows { batch, _texts: vec![] },
        Values::Texts(texts) => texts,
    }) else {
        panic!("only codes come without a value for each row")
    };
    unsafe {
        let is_valid = |row: usize| valid.is_null() || *valid.add(row / 8) >> (row % 8) & 1 == 1;
        assert_eq!((found, rows), ((0..count).filter(|row| is_valid(*row)).count(), count), "there's a code for each row that isn't null");
        assert!((0..ROWS_PER_STEP - 1).all(|i| *codes.add(found + i) == 0), "zeros come after the codes");
        assert!((0..found).all(|i| (*codes.add(i) as usize) < entry_count) && entry_count > 0, "each code has an entry");
        let mut codes = (0..found).map(|i| *codes.add(i));
        let mut texts: Vec<Bytes> = (0..count).map(|row| if is_valid(row) { *entries.add(codes.next().unwrap() as usize) } else { Bytes::default() }).collect();
        texts.resize(count.next_multiple_of(ROWS_PER_STEP), Bytes::default());
        InRows { batch: ColumnBatch { values: texts.as_ptr().cast(), valid }, _texts: texts }
    }
}

/// Some rows of a batch, also if it only has all of them.
pub fn some_rows(batch: &mut vortex::Batch, column: usize, rows: &[u32], ty: Type) -> Result<Vec<String>> {
    if let Some(values) = batch.read(column, Some(rows))? {
        let some = in_rows(values, rows.len());
        return Ok((0..rows.len()).map(|row| printed(some.batch, row, ty)).collect());
    }
    let count = batch.rows().len();
    let all = in_rows(batch.read(column, None)?.expect("all rows can be read"), count);
    Ok(rows.iter().map(|row| printed(all.batch, *row as usize, ty)).collect())
}

/// The value of a row, as our engine would print it.
pub fn printed(batch: ColumnBatch, row: usize, ty: Type) -> String {
    use extension::ColumnType;
    use runtime::Value;
    // The batch says that all of this can be read.
    unsafe {
        if !batch.valid.is_null() && *batch.valid.add(row / 8) >> (row % 8) & 1 == 0 {
            let is_empty = ty.stored() != ColumnType::Text || batch.values.cast::<Bytes>().add(row).read_unaligned() == Bytes::default();
            assert!(is_empty, "there has to be an empty text or list in place of a null");
            return "NULL".into();
        }
        match ty.stored() {
            ColumnType::Int32 => Value::new(batch.values.cast::<i32>().add(row).read_unaligned() as i64, ty).to_string(),
            ColumnType::Int64 => Value::new(batch.values.cast::<i64>().add(row).read_unaligned(), ty).to_string(),
            ColumnType::Text => {
                let text = batch.values.cast::<Bytes>().add(row).read_unaligned();
                Value::of_bytes(text.bytes(), ty).to_string()
            }
        }
    }
}

/// The files that others have written, see `scripts/vortex_files.py`, without their endings.
pub fn files() -> Vec<String> {
    let folder = folder().read_dir().expect("they are checked in");
    let mut names: Vec<String> = folder.filter_map(|file| Some(file.unwrap().file_name().to_str()?.strip_suffix(".vortex")?.to_string())).collect();
    names.sort();
    assert!(names.len() >= 19, "there are only {names:?}");
    names
}

pub fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/files")
}

pub fn file(name: &str) -> Vec<u8> {
    std::fs::read(folder().join(format!("{name}.vortex"))).unwrap()
}
