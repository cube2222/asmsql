//! What a query can say about files with lines: `read_csv('logs/*.txt', delim = ';', nullstr = 'NA')`.

use extension::{GivenOption, Names, Setting, WrongOption};

/// The names of everything about CSV.
pub const CSV: Names = Names {
    name: "csv",
    endings: &["csv", "tsv"],
    can_be_compressed: true,
    functions: &["read_csv", "read_csv_auto"],
    options: &[
        ("delim", &["sep", "delimiter", "separator"]),
        ("quote", &[]),
        ("escape", &[]),
        ("header", &[]),
        ("skip", &[]),
        ("names", &["column_names"]),
        ("nullstr", &["null"]),
        ("all_varchar", &[]),
        ("null_padding", &[]),
        COLUMNS,
        TYPES,
        DATE_FORMAT,
        TIMESTAMP_FORMAT,
        SAMPLE_SIZE,
        ("ignore_errors", &[]),
        AUTO_DETECT,
    ],
};

/// The same for JSON.
pub const JSON: Names = Names {
    name: "json",
    endings: &["json", "jsonl", "ndjson"],
    can_be_compressed: true,
    functions: &["read_json", "read_json_auto", "read_ndjson", "read_ndjson_auto"],
    options: &[("format", &[]), COLUMNS, TYPES, DATE_FORMAT, TIMESTAMP_FORMAT, SAMPLE_SIZE, AUTO_DETECT],
};

type Name = (&'static str, &'static [&'static str]);

const COLUMNS: Name = ("columns", &[]);
const TYPES: Name = ("types", &["dtypes", "column_types"]);
const DATE_FORMAT: Name = ("dateformat", &["date_format"]);
const TIMESTAMP_FORMAT: Name = ("timestampformat", &["timestamp_format"]);
const SAMPLE_SIZE: Name = ("sample_size", &[]);
const AUTO_DETECT: Name = ("auto_detect", &[]);

/// What a query has said.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Given {
    /// Whether all files say together what the columns are, instead of the first ones.
    pub by_name: bool,
    /// How many rows to look at for finding out what the columns are.
    pub sample: Option<usize>,
    pub delimiter: Option<u8>,
    /// `Some(None)` is for files without quotes.
    pub quote: Option<Option<u8>>,
    /// Whether the first line has the names of the columns.
    pub header: Option<bool>,
    /// How many lines come before that.
    pub skip: usize,
    /// What else stands for null.
    pub nulls: Vec<String>,
    /// For the first columns, instead of those in the file.
    pub names: Vec<String>,
    /// All columns, with their types as they are written.
    pub columns: Vec<(String, String)>,
    pub types: ColumnTypes,
    pub all_text: bool,
    pub date_format: Option<String>,
    pub timestamp_format: Option<String>,
    /// Whether rows are left out if they have a value that the query needs and that can't be converted.
    pub ignores_errors: bool,
}

/// The types of some columns, as they are written.
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnTypes {
    ByName(Vec<(String, String)>),
    /// Of the first ones.
    InOrder(Vec<String>),
}

impl Default for ColumnTypes {
    fn default() -> Self {
        ColumnTypes::InOrder(vec![])
    }
}

impl Given {
    pub fn new(options: &[GivenOption]) -> Result<Given, WrongOption> {
        let mut given = Given::default();
        for (number, GivenOption { name, setting }) in options.iter().enumerate() {
            given.set(name, setting.clone()).map_err(|why| WrongOption { number, why: why.into() })?;
        }
        Ok(given)
    }

    fn set(&mut self, option: &str, setting: Setting) -> Result<(), &'static str> {
        use Setting::*;
        const YES_OR_NO: &str = "It's `true` or `false`";
        const TEXT: &str = "It has to be a text";
        const TYPES: &str = "It has to be like `{'a': 'INTEGER'}`";
        const BOTH: &str = "There can't be `columns` and `types`, because `columns` has types already";
        let is_set = setting.as_bool().ok_or(YES_OR_NO);
        match (option, setting) {
            ("delim", Text(text)) => self.delimiter = Some(single_byte(&text)?.filter(|byte| !b"\"\r\n".contains(byte)).ok_or("It can't be empty, a quote, or a line break")?),
            ("quote", Text(text)) => self.quote = Some(single_byte(&text)?),
            // Two quotes are one, whichever character that is.
            ("escape", Text(text)) => match single_byte(&text)? {
                Some(byte) if byte == self.quote.unwrap_or(Some(b'"')).unwrap_or(byte) => {}
                _ => return Err("We only know the way where a quote in a text is written twice, so it has to be the same as `quote`, and come after it"),
            },
            ("delim" | "quote" | "escape", _) => return Err(TEXT),
            ("header", _) => self.header = Some(is_set?),
            ("skip", Number(lines @ 0..)) => self.skip = lines as usize,
            ("skip", _) => return Err("It's a number of lines"),
            ("names", List(names)) => self.names = names,
            ("names", _) => return Err("It's a list of names"),
            ("nullstr", Text(null)) => self.nulls = vec![null],
            ("nullstr", List(nulls)) => self.nulls = nulls,
            ("nullstr", _) => return Err("It's a text, or a list of them"),
            ("all_varchar", _) => self.all_text = is_set?,
            // Values that are missing at the end of a line are always null.
            ("null_padding", _) => _ = is_set?,
            ("columns", _) if self.types != ColumnTypes::default() => return Err(BOTH),
            ("types", _) if !self.columns.is_empty() => return Err(BOTH),
            ("columns", Named(columns)) => self.columns = columns,
            ("types", Named(types)) => self.types = ColumnTypes::ByName(types),
            ("types", List(types)) => self.types = ColumnTypes::InOrder(types),
            ("columns" | "types", _) => return Err(TYPES),
            ("dateformat", Text(format)) => self.date_format = Some(format).filter(|format| format != "auto"),
            ("timestampformat", Text(format)) => self.timestamp_format = Some(format).filter(|format| format != "auto"),
            ("dateformat" | "timestampformat", _) => return Err("It has to be a format such as `'%d.%m.%Y'`"),
            ("sample_size", Number(-1)) => self.sample = Some(usize::MAX),
            ("sample_size", Number(rows @ 1..)) => self.sample = Some(rows as usize),
            ("sample_size", _) => return Err("It's a number of rows, or -1 for all of them"),
            ("ignore_errors", _) => self.ignores_errors = is_set?,
            // What isn't given is always found out.
            ("auto_detect", _) => {
                if is_set != Ok(true) {
                    return Err("What isn't given is always found out from the first rows");
                }
            }
            // The start of a file says that as well.
            ("format", Text(name)) if ["auto", "newline_delimited", "nd", "array", "unstructured"].contains(&&name.to_lowercase()[..]) => {}
            ("format", _) => return Err("There are `auto`, `newline_delimited`, `array` and `unstructured`, and we find out by ourselves which one it is"),
            _ => unreachable!("these are all of them"),
        }
        Ok(())
    }
}

/// `None` for an empty text.
fn single_byte(text: &str) -> Result<Option<u8>, &'static str> {
    match text.as_bytes() {
        [] => Ok(None),
        b"\\t" => Ok(Some(b'\t')),
        [byte] => Ok(Some(*byte)),
        _ => Err("We only support a single byte"),
    }
}
