//! Files with options, as in DuckDB:
//!
//! ```text
//! SELECT * FROM read_csv('logs/*.txt', delim = ';', nullstr = 'NA') AS l
//! ```
//!
//! Such a function becomes a table whose name is all of that. So nobody has to know about options, apart from whoever looks for the files of a table, and two of them with the same options are the
//! same table. Mistakes in the options are errors while parsing.

use super::{expression, formats, statement::{tokenized, with_syntax}, types, unsupported, walk::walk_mut};
use crate::{Comparison, Error, Expr, Result, Type, Zone, moments::MomentFormat};
use sqlparser::ast::{self, BinaryOperator, FunctionArg, FunctionArgExpr, Ident, ObjectNamePart, TableAlias, TableFactor, UnaryOperator, VisitorMut};
use std::{ops::ControlFlow, sync::Arc};

/// What a function reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Csv,
    Json,
    Parquet,
}

/// The files of a table, and how to read them.
#[derive(Clone, Debug, PartialEq)]
pub struct FileSource {
    pub kind: FileKind,
    /// Each of them can have wildcards.
    pub paths: Vec<String>,
    pub options: FileOptions,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileOptions {
    /// Whether all files say together what the columns are, instead of the first one.
    pub by_name: Option<bool>,
    /// Whether folders such as `year=2024` are columns.
    pub folders: Option<bool>,
    /// What the column with the name of the file is called, if it's a part of `*`.
    pub file_name: Option<String>,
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

const FUNCTIONS: [(&str, FileKind); 8] = [
    ("read_csv", FileKind::Csv),
    ("read_csv_auto", FileKind::Csv),
    ("read_json", FileKind::Json),
    ("read_json_auto", FileKind::Json),
    ("read_ndjson", FileKind::Json),
    ("read_ndjson_auto", FileKind::Json),
    ("read_parquet", FileKind::Parquet),
    ("parquet_scan", FileKind::Parquet),
];

fn kind_of(function: &str) -> Option<FileKind> {
    FUNCTIONS.iter().find(|(name, _)| name.eq_ignore_ascii_case(function)).map(|(_, kind)| *kind)
}

/// The name of an option, others for it, and which kinds of files have it.
type OptionName = (&'static str, &'static [&'static str], &'static [FileKind]);

const ALL: &[FileKind] = &[FileKind::Csv, FileKind::Json, FileKind::Parquet];
const LINES: &[FileKind] = &[FileKind::Csv, FileKind::Json];
const CSV: &[FileKind] = &[FileKind::Csv];
const JSON: &[FileKind] = &[FileKind::Json];

const OPTIONS: &[OptionName] = &[
    ("delim", &["sep", "delimiter", "separator"], CSV),
    ("quote", &[], CSV),
    ("escape", &[], CSV),
    ("header", &[], CSV),
    ("skip", &[], CSV),
    ("names", &["column_names"], CSV),
    ("nullstr", &["null"], CSV),
    ("all_varchar", &[], CSV),
    ("null_padding", &[], CSV),
    ("format", &[], JSON),
    ("columns", &[], LINES),
    ("types", &["dtypes", "column_types"], LINES),
    ("dateformat", &["date_format"], LINES),
    ("timestampformat", &["timestamp_format"], LINES),
    ("sample_size", &[], LINES),
    ("ignore_errors", &[], CSV),
    ("auto_detect", &[], LINES),
    ("compression", &[], ALL),
    ("binary_as_string", &[], &[FileKind::Parquet]),
    ("filename", &[], ALL),
    ("hive_partitioning", &[], ALL),
    ("union_by_name", &[], ALL),
];

/// What an option is set to.
#[derive(Debug)]
enum Setting {
    Bool(bool),
    Number(i64),
    Text(String),
    List(Vec<String>),
    /// Texts with names, as in `{'a': 'INTEGER'}`.
    Named(Vec<(String, String)>),
}

/// Replaces all of these functions in a query.
pub(super) fn as_tables(query: &mut ast::Query) -> Result<()> {
    struct Replace(Result<()>);
    impl VisitorMut for Replace {
        type Break = ();

        fn pre_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
            self.0 = as_table(table);
            if self.0.is_err() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    let mut replace = Replace(Ok(()));
    _ = walk_mut(query, &mut replace);
    replace.0
}

fn as_table(table: &mut TableFactor) -> Result<()> {
    let (name, args, alias) = match &*table {
        TableFactor::Table { name, args: Some(ast::TableFunctionArgs { args, settings: None }), alias, with_ordinality: false, .. } => (name, args, alias),
        TableFactor::Function { name, args, alias, with_ordinality: false, .. } => (name, args, alias),
        _ => return Ok(()),
    };
    let [ObjectNamePart::Identifier(function)] = &name.0[..] else { return Ok(()) };
    let Some(kind) = kind_of(&function.value) else { return Ok(()) };
    let source = FileSource::new(&function.value, kind, args)?;
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    // If the options don't matter, it's the same as the path on its own.
    let own = match &source.paths[..] {
        [path] if source.options == FileOptions::default() && FileKind::of(path) == Some(kind) => path.clone(),
        _ => format!("{}({})", function.value.to_lowercase(), args.join(", ")),
    };
    let alias = alias.clone().unwrap_or_else(|| TableAlias { explicit: true, name: Ident::new(function.value.to_lowercase()), columns: vec![], at: None });
    // It keeps its place, which says where a name was used.
    let name = Ident { value: own, quote_style: Some('"'), span: function.span };
    let sql = tokenized("SELECT * FROM x").and_then(with_syntax)?;
    let ast::SetExpr::Select(mut select) = *sql.body else { unreachable!("it's a `SELECT`") };
    let mut new = select.from.remove(0).relation;
    let TableFactor::Table { name: of_new, alias: of_alias, .. } = &mut new else { unreachable!("it's a table") };
    (*of_new, *of_alias) = (ast::ObjectName(vec![ObjectNamePart::Identifier(name)]), Some(alias));
    *table = new;
    Ok(())
}

/// A URL without what comes after its path: `https://example.com/x.csv?token=123`. Anything else stays the same.
pub fn without_query(name: &str) -> &str {
    let is_url = name.starts_with("https://") || name.starts_with("http://");
    name.split(['?', '#']).next().filter(|_| is_url).unwrap_or(name)
}

impl FileKind {
    /// Goes by the end of the name, which can also say how the file is compressed.
    pub fn of(path: &str) -> Option<FileKind> {
        let path = without_query(path).to_lowercase();
        let without = [".gz", ".zst"].iter().find_map(|ending| path.strip_suffix(ending));
        match without.unwrap_or(&path).rsplit_once('.')?.1 {
            "parquet" if without.is_none() => Some(FileKind::Parquet),
            "json" | "jsonl" | "ndjson" => Some(FileKind::Json),
            "csv" | "tsv" => Some(FileKind::Csv),
            _ => None,
        }
    }
}

/// `'x'`, `-1`, `true`, `['a', 'b']` or `{'a': 'x'}`
fn setting(value: &ast::Expr) -> Option<Setting> {
    let texts = |values: &[ast::Expr]| values.iter().map(expression::constant_text).collect::<Option<Vec<_>>>();
    match value {
        ast::Expr::Nested(inner) => setting(inner),
        ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Boolean(value), .. }) => Some(Setting::Bool(*value)),
        ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Number(number, _), .. }) => number.parse().ok().map(Setting::Number),
        ast::Expr::UnaryOp { op: UnaryOperator::Minus, expr } => if let Setting::Number(number) = setting(expr)? { Some(Setting::Number(-number)) } else { None },
        ast::Expr::Array(ast::Array { elem, .. }) => texts(elem).map(Setting::List),
        ast::Expr::Dictionary(fields) => fields.iter().map(|field| Some((field.key.value.clone(), expression::constant_text(&field.value)?))).collect::<Option<Vec<_>>>().map(Setting::Named),
        _ => expression::constant_text(value).map(Setting::Text),
    }
}

impl FileSource {
    /// The one that a table stands for. Without a function, that's a path, and its end says what kind of files these are. `None` if it can't be one.
    pub fn of(table: &str) -> Option<FileSource> {
        let function = table.split_once('(').and_then(|(function, _)| Some((function, kind_of(function)?)));
        let Some((function, kind)) = function else {
            return Some(FileSource { kind: FileKind::of(table)?, paths: vec![table.into()], options: FileOptions::default() });
        };
        let query = tokenized(&format!("SELECT * FROM {table}")).and_then(with_syntax).ok()?;
        let ast::SetExpr::Select(select) = &*query.body else { return None };
        match &select.from.first()?.relation {
            TableFactor::Table { args: Some(ast::TableFunctionArgs { args, .. }), .. } | TableFactor::Function { args, .. } => FileSource::new(function, kind, args).ok(),
            _ => None,
        }
    }

    fn new(function: &str, kind: FileKind, args: &[FunctionArg]) -> Result<FileSource> {
        let mut args = args.iter().map(|arg| match arg {
            // The parser takes `a = 1` for a comparison, and `a := 1` for an assignment.
            FunctionArg::Unnamed(FunctionArgExpr::Expr(ast::Expr::BinaryOp { left, op: BinaryOperator::Eq | BinaryOperator::Assignment, right })) if let ast::Expr::Identifier(name) = &**left => Ok((Some(name.value.to_lowercase()), &**right)),
            FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) => Ok((None, value)),
            FunctionArg::Named { name, arg: FunctionArgExpr::Expr(value), .. } => Ok((Some(name.value.to_lowercase()), value)),
            FunctionArg::ExprNamed { name: ast::Expr::Identifier(name), arg: FunctionArgExpr::Expr(value), .. } => Ok((Some(name.value.to_lowercase()), value)),
            _ => unsupported(format!("`{arg}` in `{function}`")),
        });
        let first = args.next().transpose()?;
        let paths = match first {
            Some((None, path)) => match setting(path) {
                Some(Setting::Text(path)) => vec![path],
                Some(Setting::List(paths)) if !paths.is_empty() => paths,
                _ => return unsupported(format!("`{path}` in `{function}`. There has to be a path or a list of paths")),
            },
            _ => return unsupported(format!("`{function}` without a path")),
        };
        let (mut options, mut given) = (FileOptions::default(), vec![]);
        for arg in args {
            let (Some(name), value) = arg? else { return unsupported(format!("`{function}` with a second path. Several of them are a list, as in `{function}(['a', 'b'])`")) };
            let has = |(own, others, _): &&OptionName| *own == name || others.contains(&&name[..]);
            let Some((option, ..)) = OPTIONS.iter().filter(|(.., kinds)| kinds.contains(&kind)).find(has) else {
                let names: Vec<&str> = OPTIONS.iter().filter(|(.., kinds)| kinds.contains(&kind)).map(|(name, ..)| *name).collect();
                return Err(Error::Unsupported(format!("the option `{name}` of `{function}`. There are {}", names.join(", "))));
            };
            if given.contains(option) {
                return unsupported(format!("`{function}` with `{option}` twice"));
            }
            given.push(option);
            let wrong = |what: &str| unsupported(format!("`{name} = {value}` in `{function}`. {what}"));
            match setting(value).map(|setting| options.set(option, setting)) {
                Some(Ok(())) => {}
                Some(Err(what)) => return wrong(what),
                None => return wrong("It has to be a constant"),
            }
        }
        if !options.columns.is_empty() && options.types != ColumnTypes::default() {
            return unsupported(format!("`{function}` with `columns` and `types`, because `columns` has types already"));
        }
        Ok(FileSource { kind, paths, options })
    }
}

type Set = std::result::Result<(), &'static str>;

impl FileOptions {
    fn set(&mut self, option: &str, setting: Setting) -> Set {
        use Setting::*;
        const YES_OR_NO: &str = "It's `true` or `false`";
        const TEXT: &str = "It has to be a text";
        const TYPES: &str = "It has to be like `{'a': 'INTEGER'}`";
        let setting = match setting {
            // DuckDB takes these as well.
            Text(text) if ["true", "false"].contains(&&text.to_lowercase()[..]) && option != "nullstr" => Bool(text.eq_ignore_ascii_case("true")),
            Number(number @ (0 | 1)) if !["skip", "sample_size"].contains(&option) => Bool(number == 1),
            setting => setting,
        };
        match (option, setting) {
            ("delim", Text(text)) => self.delimiter = Some(single_byte(&text)?.filter(|byte| !b"\"\r\n".contains(byte)).ok_or("It can't be empty, a quote, or a line break")?),
            ("quote", Text(text)) => self.quote = Some(single_byte(&text)?),
            // Two quotes are one, whichever character that is.
            ("escape", Text(text)) => match single_byte(&text)? {
                Some(byte) if byte == self.quote.unwrap_or(Some(b'"')).unwrap_or(byte) => {}
                _ => return Err("We only know the way where a quote in a text is written twice, so it has to be the same as `quote`, and come after it"),
            },
            ("header", Bool(header)) => self.header = Some(header),
            ("skip", Number(lines @ 0..)) => self.skip = lines as usize,
            ("skip", _) => return Err("It's a number of lines"),
            ("names", List(names)) => self.names = names,
            ("nullstr", Text(null)) => self.nulls = vec![null],
            ("nullstr", List(nulls)) => self.nulls = nulls,
            ("nullstr", _) => return Err("It's a text, or a list of them"),
            ("all_varchar", Bool(all_text)) => self.all_text = all_text,
            // Values that are missing at the end of a line are always null.
            ("null_padding", Bool(_)) => {}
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
            ("ignore_errors", Bool(ignores_errors)) => self.ignores_errors = ignores_errors,
            // What isn't given is always found out.
            ("auto_detect", Bool(true)) => {}
            ("auto_detect", _) => return Err("What isn't given is always found out from the first rows"),
            // The first bytes of a file say how it's compressed.
            ("compression", Text(name)) if ["auto", "auto_detect", "none", "uncompressed", "gzip", "zstd", "snappy"].contains(&&name.to_lowercase()[..]) => {}
            ("compression", _) => return Err("There are gzip and zstd"),
            // The start of a file says that as well.
            ("format", Text(name)) if ["auto", "newline_delimited", "nd", "array", "unstructured"].contains(&&name.to_lowercase()[..]) => {}
            ("format", _) => return Err("There are `auto`, `newline_delimited`, `array` and `unstructured`, and we find out by ourselves which one it is"),
            ("binary_as_string", Bool(true)) => {}
            ("binary_as_string", _) => return Err("Bytes are always read as text"),
            ("filename", Bool(is_shown)) => self.file_name = is_shown.then(|| "filename".into()),
            ("filename", Text(name)) => self.file_name = Some(name),
            ("hive_partitioning", Bool(folders)) => self.folders = Some(folders),
            ("union_by_name", Bool(by_name)) => self.by_name = Some(by_name),
            (_, Bool(_) | Number(_) | List(_) | Named(_)) if ["delim", "quote", "escape"].contains(&option) => return Err(TEXT),
            ("names", _) => return Err("It's a list of names"),
            _ => return Err(YES_OR_NO),
        }
        Ok(())
    }
}

/// `None` for an empty text.
fn single_byte(text: &str) -> std::result::Result<Option<u8>, &'static str> {
    match text.as_bytes() {
        [] => Ok(None),
        b"\\t" => Ok(Some(b'\t')),
        [byte] => Ok(Some(*byte)),
        _ => Err("We only support a single byte"),
    }
}

/// The type with this name in SQL.
pub fn type_named(name: &str, zone: Zone) -> Result<Type> {
    let unknown = || Error::Unsupported(format!("the type {name}"));
    let query = tokenized(&format!("SELECT CAST(NULL AS {name})")).and_then(with_syntax).map_err(|_| unknown())?;
    let ast::SetExpr::Select(select) = &*query.body else { return Err(unknown()) };
    match &select.projection[..] {
        [ast::SelectItem::UnnamedExpr(ast::Expr::Cast { data_type, .. })] => expression::type_in(data_type, zone),
        _ => Err(unknown()),
    }
}

/// How a column becomes what its table says, if the reader can't do that on its own. Then the reader only returns the text of its values, or JSON, or a larger number.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadAs {
    /// Texts that stand for null.
    pub nulls: Vec<Vec<u8>>,
    pub format: Option<Arc<MomentFormat>>,
    pub ty: Type,
}

impl ReadAs {
    /// It's an error if there's no such cast.
    pub fn value(&self, column: Expr) -> Result<Expr> {
        let ReadAs { nulls, format, ty } = self;
        let with_null = |value: Expr, null: &Vec<u8>| -> Result<Expr> { Ok(Expr::case(types::compare(Comparison::Eq, column.clone(), Expr::text(null))?, Expr::null(column.ty), value)) };
        let value = nulls.iter().try_fold(column.clone(), with_null)?;
        match format {
            Some(format) => types::cast(Expr::moment(value, format.clone()), *ty),
            // Without its quotes.
            None if (value.ty, *ty) == (Type::Json, Type::Text) => Ok(types::text_of_json(value)),
            None => types::cast(value, *ty),
        }
    }
}

/// A format as in C, such as `%d.%m.%Y`, for dates or for timestamps. The latter have a time zone or nanoseconds if the format does.
pub fn moment_format(format: &str, is_date: bool, zone: Zone) -> Result<MomentFormat> {
    formats::moment_format(format, is_date, zone)
}
