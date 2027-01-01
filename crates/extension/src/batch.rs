//! Batches of rows, the way that generated code reads them.
//!
//! It never checks any of this, so whoever makes a batch has to guarantee what's said here. That's the case for files as well that come from somebody that nobody trusts.

use crate::Result;

/// How many rows the generated code gets at once. A multiple of 64, so that batches start at whole
/// words of a bitmap.
pub const BATCH: usize = 2048;

/// Generated code can go through a batch in steps of so many rows, also at its end.
pub const ROWS_PER_STEP: usize = 8;

/// One column of a batch.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ColumnBatch {
    /// A value for each row, with anything in place of nulls. They don't have to be aligned, and
    /// it must be possible to read up to the next multiple of [`ROWS_PER_STEP`].
    pub values: *const u8,
    /// A bit for each row, set if it isn't null. Only used by the code for batches with nulls. It must
    /// be possible to read up to the next multiple of 64 rows.
    pub valid: *const u8,
}

/// What a reader has of a column for the rows of a batch. Everything that these point to stays as it is until the next batch.
#[derive(Clone, Copy, Debug)]
pub enum Values {
    /// A value for each row that was asked for. Texts are empty in place of nulls.
    Rows(ColumnBatch),
    Texts(Texts),
}

/// Texts, or something else that's stored like them. Nulls leave no gaps.
#[derive(Clone, Copy, Debug)]
pub struct Texts {
    pub values: TextValues,
    /// How many there are.
    pub count: usize,
    /// For how many rows: those that were asked for, or all of the batch, because the reader had to go through these anyway.
    pub rows: usize,
    /// A bit for each row, set if it has one. Null if all of them do. It must be possible to read up to the next multiple of 64 rows.
    pub valid: *const u8,
}

#[derive(Clone, Copy, Debug)]
pub enum TextValues {
    /// It must be possible to read [`ROWS_PER_STEP`] more of them.
    Texts(*const Bytes),
    /// The number of an entry in the dictionary for each text, followed by 7 zeros. The engine doesn't look whether there is such an entry, so whoever reads the codes from a file has to.
    Codes(*const u32, Dictionary),
}

/// The engine only calculates a function once for each entry, unless few rows are left.
#[derive(Clone, Copy, Debug)]
pub struct Dictionary {
    /// They stay there until [`end_dictionaries`](crate::PassOn::end_dictionaries).
    pub entries: *const Bytes,
    /// At least one, because the zeros after the codes are looked up as well. After the last entry, [`TEXT_SLACK`] more bytes can be read.
    pub count: usize,
    /// Results for the entries are kept for as long as this stays the same. So another dictionary of the same column needs another number.
    pub number: u64,
}

/// The same for a column with numbers.
#[derive(Clone, Copy, Debug)]
pub struct NumberDictionary {
    /// They stay there until [`end_dictionaries`](crate::PassOn::end_dictionaries).
    pub entries: *const u8,
    pub count: usize,
    /// See [`Dictionary::number`].
    pub number: u64,
    /// How many different codes [`ReadBatch::read_as`] can look up, at least as many as there are entries. Those after them get a 0. It can grow, although it's still the same dictionary.
    pub codes: usize,
}

/// The text of some JSON where nobody has looked for its end yet.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Unread {
    pub start: *const u8,
    /// Where it ends at the latest, such as the end of its line. There can be anything after the value. If there's no value, that's the same as the start.
    pub end: *const u8,
}

/// The rows that a reader of a file is at. The engine only asks for a column once something needs it. The columns are those of the file that a scan needs, in the order in which they first
/// come among the columns of the scan.
pub trait ReadBatch {
    /// A column in all rows, or only in some of them, because nothing needs the others. After the numbers of these come 7 more that are 0. `None` if it isn't faster than reading all of them.
    /// Only [`Texts`] can also be for all rows if just some were asked for.
    ///
    /// It's called once for each column that isn't [answered](Self::answers), or a second time for all rows if it was `None`.
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<Values>>;

    /// The dictionary of a column with numbers, if all rows of the batch have codes for it. Its entries are values of the column's type. The engine asks for it before it reads the column, and
    /// only if it can do something once for each entry.
    fn dictionary(&mut self, _column: usize) -> Result<Option<NumberDictionary>> {
        Ok(None)
    }

    /// The same as [`read`](Self::read) for a column with a [dictionary](Self::dictionary), but each row gets the number of its entry in place of the value, and 0 if it's null. The engine has made
    /// these numbers up, and there are as many as the dictionary [asks for](NumberDictionary::codes). That's as fast as looking up the value. Without any numbers, it's the code itself.
    fn read_as(&mut self, _column: usize, _rows: Option<&[u32]>, _numbers: Option<&[u32]>) -> Result<ColumnBatch> {
        unreachable!("it has no dictionary")
    }

    /// Which rows match one of the [patterns](crate::Needs::patterns) of a column with texts: 1 or 0 with 32 bits for each of these rows, and no more than these. Nulls are the same as when the
    /// column is read. `None` if that isn't faster than reading the texts, and then the engine compares them itself. It can be another answer for each batch, and for few rows.
    ///
    /// The texts of the same rows, or of some of them, can still be read later.
    fn matching(&mut self, _column: usize, _pattern: usize, _rows: Option<&[u32]>) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }

    /// The same as [`read`](Self::read) for JSON, if the query only needs some values within it: an [`Unread`] for each of these rows, so that nobody has to go through the rest. `None` if the column isn't JSON, or if
    /// the format doesn't have it as text. Then it's read like any other.
    fn unread(&mut self, _column: usize, _rows: Option<&[u32]>) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }

    /// The exact text of one of these, or what's wrong with it. The engine only needs that for a few unusual ones.
    fn text_of(&self, _unread: Unread) -> Result<&[u8]> {
        unreachable!("nothing is unread")
    }

    /// Whether all rows can be read. If not, that's only an error if one of those that can't is left after filtering.
    fn can_read_all(&mut self) -> bool {
        true
    }

    /// Where rows are in their file, for all of the batch or for some of them, after what's in there already. No other row of the file has the same place, and later ones have larger places.
    /// That can be the number of the row, or where its line starts, up to 2^40.
    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>);

    /// Whether the reader calculates everything itself that the query needs of a column, because that's faster than making its values.
    fn answers(&self, _column: usize) -> bool {
        false
    }

    /// One of these results, by its number among those of the column. If it's asked for only some rows, `are_last` is whether no other column needs any more of them. Then it can only be asked
    /// for fewer rows later.
    fn answer(&mut self, _column: usize, _output: usize, _rows: Option<&[u32]>, _are_last: bool) -> Result<ColumnBatch> {
        unreachable!("it has no answers")
    }

    /// Whether the values of the lists in a column can be read without making the lists. It's only asked if nothing else is needed of them.
    fn has_list_values(&self, _column: usize) -> bool {
        false
    }

    /// Those values. Each call returns the next ones of the batch, up to 2,048, and writes the row of each if that's needed. There has to be room for one more. After the last one,
    /// there are none. They are valid until the next call for the same column.
    fn list_values(&mut self, _column: usize, _rows: Option<&mut [u32]>) -> Result<ListValues> {
        unreachable!("the lists have to be read")
    }

    /// Whether single values of the lists in a column can be read without making the lists.
    fn has_items(&self, _column: usize) -> bool {
        false
    }

    /// Those values. For each of them, there's the place in the list for each row of the batch, where 1 is the first one, -1 the last one, and 0 none. If only some rows are needed, the others
    /// can have anything.
    fn items(&mut self, _column: usize, _places: &[Vec<i64>], _rows: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        unreachable!("the lists have to be read")
    }
}

/// See [`ReadBatch::list_values`].
pub struct ListValues {
    pub values: ColumnBatch,
    pub count: usize,
}

/// A string the way generated code sees it: its length in 32 bits, and then all of its bytes with zeros after
/// them, or the first 4 bytes and the address of all of them.
///
/// It must be possible to read [`TEXT_SLACK`] bytes after the end of a string.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bytes {
    pub first: u64,
    pub rest: u64,
}

/// The most bytes that a string can have without an address.
pub const SHORT_TEXT: usize = 12;

/// How many bytes have to be readable after a string that has an address.
pub const TEXT_SLACK: usize = 64;

impl Bytes {
    /// Stands for something that isn't known. No string is as long as that.
    pub const UNKNOWN: Bytes = Bytes { first: u64::MAX, rest: 0 };

    /// It's only valid as long as the bytes are, if there are more than [`SHORT_TEXT`].
    pub fn new(bytes: &[u8]) -> Bytes {
        let number = |from: usize, to: usize| {
            let bytes = &bytes[from.min(bytes.len())..to.min(bytes.len())];
            bytes.iter().rev().fold(0, |number, byte| number << 8 | *byte as u64)
        };
        let len = u32::try_from(bytes.len()).expect("a string has less than 4 GB");
        let rest = if bytes.len() <= SHORT_TEXT { number(4, SHORT_TEXT) } else { bytes.as_ptr() as u64 };
        Bytes { first: number(0, 4) << 32 | len as u64, rest }
    }

    pub fn len(&self) -> usize {
        self.first as u32 as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the bytes are somewhere else.
    pub fn has_address(&self) -> bool {
        self.len() > SHORT_TEXT
    }

    /// # Safety
    /// If it has an address, there must be a string, for as long as the result is used.
    pub unsafe fn bytes(&self) -> &[u8] {
        let start = if self.has_address() { self.rest as *const u8 } else { (&raw const *self).cast::<u8>().wrapping_add(4) };
        unsafe { std::slice::from_raw_parts(start, self.len()) }
    }
}
