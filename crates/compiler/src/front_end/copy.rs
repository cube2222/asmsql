//! `COPY ... TO 'file'`: writes the rows of a query to a file.
//!
//! For CSV and JSON, that's a query that returns a line of the file for each row:
//!
//! ```text
//! COPY (SELECT a, s FROM t) TO 'x.csv'     →    SELECT a || ',' || csv(s) || '\n' FROM (SELECT a, s FROM t)
//! COPY (SELECT a, s FROM t) TO 'x.json'    →    SELECT json_object('a', a, 's', s) || '\n' FROM (SELECT a, s FROM t)
//! ```

use super::{Output, making_json, script::Tokens, types, unsupported};
use crate::{CsvField, Error, Expr, Facts, Origin, Plan, Program, Query, Replace, Result, TextFunction, Type, lists::values_of};
use extension::grouped;
use sqlparser::tokenizer::{Token, TokenWithSpan};
use std::collections::HashSet;

/// Where the rows of a query go.
#[derive(Clone, Debug, PartialEq)]
pub struct CopyTo {
    /// With `partitions`, that's a folder.
    pub file: String,
    pub format: CopyFormat,
    pub compression: Compression,
    pub partitions: Option<PartitionBy>,
}

/// How the bytes of a file are compressed. For Parquet, that's each page on its own, and only where it helps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Compression {
    None,
    /// Only for Parquet.
    Snappy,
    /// Not for Parquet.
    Gzip,
    Zstd,
}

/// `PARTITION_BY (a, b)`: each combination of values gets a file of its own, such as `a=1/b=2/data_0.csv`.
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionBy {
    columns: Vec<String>,
    /// Whether the files have these columns as well. Usually, only their names say what's in there.
    keeps_columns: bool,
    /// Whether the folder may have something in it already. Files with the same name are replaced, and all others stay.
    pub overwrites: bool,
}

/// The value of an option.
enum Given {
    Text(String),
    /// Names in brackets.
    Names(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum CopyFormat {
    Csv(CsvOptions),
    /// An object in each line.
    Json,
    Parquet(ParquetOptions),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParquetOptions {
    /// Whether numbers can be stored as differences, texts with their lengths first, and floats byte by byte. Some readers don't know these.
    pub has_new_encodings: bool,
    /// How many rows a row group has.
    pub row_group: usize,
}

/// As in DuckDB. A thread needs all rows of a row group at the same time, and readers can skip each of them.
const USUAL_ROW_GROUP: usize = 60 << 11;
const MOST_IN_ROW_GROUP: usize = 100_000_000;

#[derive(Clone, Debug, PartialEq)]
pub struct CsvOptions {
    pub delimiter: u8,
    pub quote: u8,
    /// What stands for null.
    pub null: Vec<u8>,
    pub has_header: bool,
}

/// What's written in the brackets at the end. Names are in lowercase.
struct Options(Vec<(String, Option<Given>)>);

impl Options {
    /// `(FORMAT csv, HEADER)`, also after `WITH`. Everything has to be used up after that.
    fn parse(mut tokens: Tokens) -> Result<Options> {
        let mut given: Vec<(String, Option<Given>)> = vec![];
        let is_expected = tokens.take("with");
        if !tokens.take_token(&Token::LParen) {
            return if is_expected || tokens.peek().is_some() { tokens.unexpected("options in brackets, such as `(FORMAT csv)`") } else { Ok(Options(given)) };
        }
        loop {
            let name = tokens.name()?.value.to_lowercase();
            if given.iter().any(|(other, _)| *other == name) {
                return unsupported(format!("the option `{}` twice", name.to_uppercase()));
            }
            let value = match tokens.peek().map(|token| &token.token) {
                None | Some(Token::Comma | Token::RParen) => None,
                Some(Token::Word(word)) => Some(Given::Text(word.value.clone())),
                Some(Token::Number(number, _)) => Some(Given::Text(number.clone())),
                Some(Token::SingleQuotedString(text)) => Some(Given::Text(text.clone())),
                Some(Token::LParen) => Some(Given::Names(tokens.names()?.into_iter().map(|name| name.value).collect())),
                Some(_) => return tokens.unexpected("the value of an option"),
            };
            if let Some(Given::Text(_)) = value {
                tokens.skip();
            }
            given.push((name, value));
            if !tokens.take_token(&Token::Comma) {
                break;
            }
        }
        if !tokens.take_token(&Token::RParen) {
            return tokens.unexpected("`)`");
        }
        if tokens.peek().is_some() { tokens.unexpected("the end of the statement") } else { Ok(Options(given)) }
    }

    /// Takes an option, if it's there.
    fn take(&mut self, names: &[&str]) -> Option<(String, Option<Given>)> {
        self.0.iter().position(|(name, _)| names.contains(&&name[..])).map(|at| self.0.remove(at)).map(|(name, value)| (name.to_uppercase(), value))
    }

    fn text(&mut self, names: &[&str]) -> Result<Option<String>> {
        match self.take(names) {
            None => Ok(None),
            Some((_, Some(Given::Text(text)))) => Ok(Some(text)),
            Some((name, None)) => unsupported(format!("the option `{name}` without a value")),
            Some((name, Some(Given::Names(_)))) => unsupported(format!("brackets for the option `{name}`")),
        }
    }

    /// The same for the names of columns, which only need brackets if there are several.
    fn columns(&mut self, name: &str) -> Result<Option<Vec<String>>> {
        match self.take(&[name]) {
            None => Ok(None),
            Some((_, Some(Given::Text(name)))) => Ok(Some(vec![name])),
            Some((_, Some(Given::Names(names)))) => Ok(Some(names)),
            Some((name, None)) => unsupported(format!("the option `{name}` without a column")),
        }
    }

    /// The same for one that's on if there's no value.
    fn switch(&mut self, name: &str) -> Result<Option<bool>> {
        let Some((name, value)) = self.take(&[name]) else { return Ok(None) };
        let value = match value {
            None => return Ok(Some(true)),
            Some(Given::Text(value)) => value.to_lowercase(),
            Some(Given::Names(names)) => names.join(", "),
        };
        match &value[..] {
            "true" | "on" | "1" => Ok(Some(true)),
            "false" | "off" | "0" => Ok(Some(false)),
            other => unsupported(format!("`{other}` for the option `{name}`, which can be true or false")),
        }
    }

    /// The same for a single character.
    fn character(&mut self, names: &[&str]) -> Result<Option<u8>> {
        match self.text(names)?.as_deref() {
            None => Ok(None),
            Some("\\t") => Ok(Some(b'\t')),
            Some(text) if let [byte] = text.as_bytes() && byte.is_ascii() && !matches!(byte, b'\n' | b'\r' | 0) => Ok(Some(*byte)),
            Some(other) => unsupported(format!("`{other}` for the option `{}`, which has to be a single ASCII character, and no line break", names[0].to_uppercase())),
        }
    }

    /// Whatever is left doesn't exist for this format.
    fn end(self, format: &str, others: &str) -> Result<()> {
        match self.0.first() {
            Some((name, _)) => unsupported(format!("the option `{}` for {format}. Those that exist are {others}, and `PARTITION_BY` for a folder with files", name.to_uppercase())),
            None => Ok(()),
        }
    }
}

/// The endings of compressed files.
const COMPRESSED: [(&str, &str); 2] = [(".gz", "gzip"), (".zst", "zstd")];

impl Compression {
    /// Goes by the option for it, or by the ending of the file.
    fn parse(given: &mut Options, by_name: Option<&str>, is_parquet: bool) -> Result<Compression> {
        let name = given.text(&["compression", "codec"])?.map(|name| name.to_lowercase());
        let name = name.as_deref().or(by_name).unwrap_or(if is_parquet { "snappy" } else { "none" });
        match (name, is_parquet) {
            ("none" | "uncompressed", _) => Ok(Compression::None),
            ("snappy", true) => Ok(Compression::Snappy),
            ("gzip", false) => Ok(Compression::Gzip),
            ("zstd", _) => Ok(Compression::Zstd),
            (other, true) => unsupported(format!("`{other}` for the option `COMPRESSION`, which can be `snappy`, `zstd` or `none` for Parquet files")),
            (other, false) => unsupported(format!("`{other}` for the option `COMPRESSION`, which can be `gzip`, `zstd` or `none` for CSV and JSON files")),
        }
    }
}

impl CopyTo {
    /// Everything after `TO`.
    pub(super) fn parse(mut tokens: Tokens) -> Result<CopyTo> {
        let file = match tokens.peek().map(|token| &token.token) {
            Some(Token::SingleQuotedString(name)) if !name.is_empty() => name.clone(),
            _ => return tokens.unexpected("the name of a file in quotes"),
        };
        tokens.skip();
        let mut given = Options::parse(tokens)?;
        let (overwrites, keeps_columns) = (given.switch("overwrite_or_ignore")?, given.switch("write_partition_columns")?);
        let partitions = given.columns("partition_by")?.map(|columns| PartitionBy { columns, overwrites: overwrites == Some(true), keeps_columns: keeps_columns == Some(true) });
        if partitions.is_none() && (overwrites.is_some() || keeps_columns.is_some()) {
            return unsupported("the options `OVERWRITE_OR_IGNORE` and `WRITE_PARTITION_COLUMNS` without `PARTITION_BY`");
        }
        let compressed = COMPRESSED.into_iter().find_map(|(ending, name)| Some((file.strip_suffix(ending)?, name)));
        let (name, by_name) = compressed.map_or((&file[..], None), |(name, compression)| (name, Some(compression)));
        let ending = name.rsplit_once('.').map_or("", |(_, ending)| ending);
        let format = match given.text(&["format"])? {
            Some(format) => format.to_lowercase(),
            None => match ending {
                "csv" | "tsv" => "csv".into(),
                "json" | "jsonl" | "ndjson" => "json".into(),
                "parquet" => "parquet".into(),
                _ => return unsupported(format!("`COPY` to `{file}`, because its ending doesn't say which format it should have. An option can: `(FORMAT csv)`, `(FORMAT json)` or `(FORMAT parquet)`")),
            },
        };
        let compression = Compression::parse(&mut given, by_name, format == "parquet")?;
        let format = match &format[..] {
            "csv" => {
                let delimiter = given.character(&["delimiter", "delim", "sep"])?.unwrap_or(if ending == "tsv" { b'\t' } else { b',' });
                let quote = given.character(&["quote"])?.unwrap_or(b'"');
                let null = given.text(&["null", "nullstr"])?.unwrap_or_default().into_bytes();
                let has_header = given.switch("header")?.unwrap_or(true);
                given.end("CSV files", "`HEADER`, `DELIMITER`, `QUOTE`, `NULL` and `COMPRESSION`")?;
                if delimiter == quote {
                    return unsupported("the same character for the options `DELIMITER` and `QUOTE`");
                }
                if null.iter().any(|byte| [delimiter, quote, b'\n', b'\r'].contains(byte)) {
                    return unsupported("a delimiter, a quote or a line break in the option `NULL`");
                }
                CopyFormat::Csv(CsvOptions { delimiter, quote, null, has_header })
            }
            "json" => {
                given.end("JSON files", "`COMPRESSION`")?;
                CopyFormat::Json
            }
            "parquet" => {
                let row_group = match given.text(&["row_group_size"])? {
                    None => USUAL_ROW_GROUP,
                    Some(rows) => match rows.parse() {
                        Ok(rows @ 1..=MOST_IN_ROW_GROUP) => rows,
                        _ => return unsupported(format!("`{rows}` for the option `ROW_GROUP_SIZE`, which is a number of rows, and at most 100 million")),
                    },
                };
                let has_new_encodings = match given.text(&["parquet_version"])?.map(|version| version.to_lowercase()).as_deref() {
                    // Whoever doesn't know them can't read the column at all, and that's worse than a larger file.
                    None | Some("v1") => false,
                    Some("v2") => true,
                    Some(other) => return unsupported(format!("`{other}` for the option `PARQUET_VERSION`, which can be `v1` or `v2`")),
                };
                given.end("Parquet files", "`COMPRESSION`, `ROW_GROUP_SIZE` and `PARQUET_VERSION`")?;
                CopyFormat::Parquet(ParquetOptions { has_new_encodings, row_group })
            }
            other => return unsupported(format!("writing files with the format `{other}`")),
        };
        Ok(CopyTo { file, format, compression, partitions })
    }

    /// Whether the rows go where results do as well.
    pub fn is_output(&self) -> bool {
        self.file == "/dev/stdout" && self.partitions.is_none()
    }

    /// The program for a file. For CSV and JSON, its result is a line for each row, and this also returns what comes before the first one. If there are partitions, the last
    /// column says in which folder the row belongs.
    pub fn rows(&self, mut program: Program) -> Result<(Program, Vec<u8>)> {
        let root = &mut program.queries[program.root];
        let outputs = root.all_outputs();
        let mut names = different_names(&outputs.iter().map(|output| output.name.clone()).collect::<Vec<_>>());
        if let (CopyFormat::Parquet(_), None) = (&self.format, &self.partitions) {
            root.names = outputs.iter().zip(&names).flat_map(|(output, name)| output.expr.ty.stored_names(name)).collect();
            return Ok((program, vec![]));
        }
        let types: Vec<Type> = outputs.iter().flat_map(|output| output.expr.ty.stored_types()).collect();
        let mut number = 0;
        let mut column = |of: &Expr| {
            number += 1;
            if types::is_null(of) { Expr::null(of.ty) } else { Expr::column(number - 1, of.ty) }
        };
        let mut columns: Vec<Expr> = outputs.iter().map(|Output { expr, .. }| if expr.is_composite() { expr.map_parts(&mut column) } else { column(expr) }).collect();
        let folder = self.partitions.as_ref().map(|partitions| partitions.take_columns(&mut names, &mut columns)).transpose()?;
        if !matches!(self.format, CopyFormat::Parquet(_)) {
            columns = columns.into_iter().map(Expr::without_small).collect();
        }
        let (mut columns, mut names, start) = match &self.format {
            CopyFormat::Csv(options) => (vec![options.line(columns)?], vec!["line".into()], if options.has_header { options.header(&names) } else { vec![] }),
            CopyFormat::Json => (vec![json_line(names, columns)?], vec!["line".into()], vec![]),
            CopyFormat::Parquet(_) => (columns, names, vec![]),
        };
        names.extend(folder.is_some().then(|| "folder".into()));
        columns.extend(folder);
        let input = Plan::Scan { origin: Origin::Query(program.root), facts: Facts::unknown(types) };
        program.root = program.queries.len();
        program.queries.push(Query::returning(input, columns.into_iter().zip(names).map(|(expr, name)| Output { expr, name }).collect()));
        Ok((program, start))
    }

    /// How the name of a file in a folder ends.
    pub fn ending(&self) -> &'static str {
        match (&self.format, self.compression) {
            (CopyFormat::Parquet(_), _) => "parquet",
            (CopyFormat::Csv(_), Compression::Gzip) => "csv.gz",
            (CopyFormat::Csv(_), Compression::Zstd) => "csv.zst",
            (CopyFormat::Csv(_), _) => "csv",
            (CopyFormat::Json, Compression::Gzip) => "json.gz",
            (CopyFormat::Json, Compression::Zstd) => "json.zst",
            (CopyFormat::Json, _) => "json",
        }
    }

    /// For people.
    pub fn describe(&self) -> String {
        let character = |byte: u8| if byte == b'\t' { "a tab".into() } else { format!("`{}`", byte as char) };
        let format = match &self.format {
            CopyFormat::Csv(options) => format!("CSV with {} between the values, and {} header", character(options.delimiter), if options.has_header { "a" } else { "no" }),
            CopyFormat::Json => "JSON with an object in each line".into(),
            CopyFormat::Parquet(options) => format!("Parquet with {} rows in each row group", grouped(options.row_group)),
        };
        let where_it_helps = if let CopyFormat::Parquet(_) = self.format { " where that helps" } else { "" };
        let compression = match self.compression {
            Compression::None => String::new(),
            Compression::Snappy => format!(", compressed with Snappy{where_it_helps}"),
            Compression::Gzip => format!(", compressed with gzip{where_it_helps}"),
            Compression::Zstd => format!(", compressed with zstd{where_it_helps}"),
        };
        let partitions = self.partitions.as_ref().map_or(String::new(), |partitions| format!(", with a folder for each {}", partitions.columns.join(" and ")));
        format!("write the rows to {} as {format}{compression}{partitions}", self.file)
    }
}

impl PartitionBy {
    /// The folder of a row, such as `a=1/b=2`. Takes out the columns that the files don't have.
    fn take_columns(&self, names: &mut Vec<String>, columns: &mut Vec<Expr>) -> Result<Expr> {
        let (mut parts, mut taken) = (vec![], vec![]);
        for name in &self.columns {
            let Some(number) = names.iter().position(|other| other.eq_ignore_ascii_case(name)) else { return Err(Error::UnknownColumn(name.clone())) };
            if taken.contains(&number) {
                return unsupported(format!("the column `{name}` twice in `PARTITION_BY`"));
            }
            taken.push(number);
            let slash = if parts.is_empty() { "" } else { "/" };
            parts.push(Expr::text(&[slash.as_bytes(), &TextFunction::PathPart.apply_text(names[number].as_bytes()), b"="].concat()));
            parts.push(folder_of(columns[number].clone())?);
        }
        if !self.keeps_columns {
            if taken.len() == columns.len() {
                return unsupported("`PARTITION_BY` all columns, because then the files have none. With `WRITE_PARTITION_COLUMNS`, they have the same ones");
            }
            let mut stays = (0..columns.len()).map(|number| !taken.contains(&number));
            columns.retain(|_| stays.next() == Some(true));
            let mut stays = (0..names.len()).map(|number| !taken.contains(&number));
            names.retain(|_| stays.next() == Some(true));
        }
        types::concat(parts)
    }
}

/// How a value is written in the name of a folder. As in DuckDB, Hive and Spark, null has a name of its own.
fn folder_of(value: Expr) -> Result<Expr> {
    let value = value.without_small();
    let null = Expr::text(b"__HIVE_DEFAULT_PARTITION__");
    if types::is_null(&value) {
        return Ok(null);
    }
    let is_there = value.clone().is_present();
    let is_simple = matches!(value.ty, Type::Boolean | Type::Int32 | Type::Int64 | Type::UInt64 | Type::Decimal { .. } | Type::LargeDecimal { .. });
    let text = types::cast(value, Type::Text)?;
    Ok(Expr::case(is_there, if is_simple { text } else { Expr::of_text(TextFunction::PathPart, text) }, null))
}

/// As in DuckDB, later columns with the same name get another one, such as `a_1`. Otherwise, nobody could read them by their names.
pub fn different_names(names: &[String]) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    let own: HashSet<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let different = |name: &String| {
        if used.insert(name.to_lowercase()) {
            return name.clone();
        }
        let free = |name: &String| !own.contains(&name.to_lowercase()) && !used.contains(&name.to_lowercase());
        let name = (1..).map(|number| format!("{name}_{number}")).find(free).expect("there are more numbers than columns");
        used.insert(name.to_lowercase());
        name
    };
    names.iter().map(different).collect()
}

impl CsvOptions {
    fn field(&self) -> CsvField {
        CsvField { delimiter: self.delimiter, quote: self.quote, null: self.null.clone() }
    }

    fn header(&self, names: &[String]) -> Vec<u8> {
        let names: Vec<Vec<u8>> = names.iter().map(|name| self.field().apply(name.as_bytes())).collect();
        [names.join(&self.delimiter), b"\n".to_vec()].concat()
    }

    fn line(&self, columns: Vec<Expr>) -> Result<Expr> {
        let mut parts = vec![];
        for column in columns {
            parts.extend((!parts.is_empty()).then(|| Expr::text(&[self.delimiter])));
            parts.push(self.value(column)?);
        }
        parts.push(Expr::text(b"\n"));
        types::concat(parts)
    }

    /// A value, or what stands for null.
    fn value(&self, value: Expr) -> Result<Expr> {
        let null = Expr::text(&self.null);
        if types::is_null(&value) {
            return Ok(null);
        }
        let is_there = value.clone().is_present();
        let (ty, text) = (value.ty, types::cast(value, Type::Text)?);
        let text = if self.needs_quotes(ty) { Expr::of_text(TextFunction::Csv(self.field()), text) } else { text };
        Ok(Expr::case(is_there, text, null))
    }

    /// Whether some values of a type need quotes.
    fn needs_quotes(&self, ty: Type) -> bool {
        let possible: &[u8] = match ty.without_zone() {
            Type::Boolean => b"truefalse",
            Type::Int32 | Type::Int64 | Type::UInt64 | Type::Decimal { .. } | Type::LargeDecimal { .. } => b"0123456789-.",
            Type::Float32 | Type::Float64 => b"0123456789-+.einfa",
            // Some are infinite, or before the year 1.
            Type::Date | Type::Time | Type::TimeNs | Type::Timestamp | Type::TimestampNs => b"0123456789-+:. (BC)infty",
            Type::Interval(_) => b"0123456789-:. yearsmonthsdays",
            _ => return true,
        };
        let can_be_null = !self.null.is_empty() && self.null.iter().all(|byte| possible.contains(byte));
        can_be_null || [self.delimiter, self.quote].iter().any(|byte| possible.contains(byte))
    }
}

/// `{"a":1,"b":"x"}`
fn json_line(names: Vec<String>, columns: Vec<Expr>) -> Result<Expr> {
    let has_json = columns.iter().flat_map(|column| column.ty.stored_types()).any(|mut ty| {
        while let Some(of) = values_of(ty) {
            ty = of;
        }
        ty == Type::Json
    });
    let object = making_json::of_fields(names.iter().map(|name| Expr::text(name.as_bytes())).zip(columns).collect())?.as_text(Type::Text);
    // JSON stays as it was written, also with line breaks between its values. Within strings, they always have an escape.
    let object = if has_json { Expr::of_text(TextFunction::Replace(Replace::new(b"\n", b" ")), object) } else { object };
    types::concat(vec![object, Expr::text(b"\n")])
}

/// The query of `COPY (SELECT ...) TO`, `COPY a TO`, or `COPY a (x, y) TO`, and what comes after `TO`.
pub(super) fn split(mut tokens: Tokens) -> Result<(Vec<TokenWithSpan>, Tokens)> {
    if ["select", "from", "with", "values", "table"].iter().any(|word| tokens.is_next(word)) {
        return unsupported("`COPY` of a query without brackets. It should be `COPY (SELECT ...) TO 'file.csv'`");
    }
    let mut depth = 0;
    let to = tokens.rest().iter().position(|token| {
        match token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        depth == 0 && matches!(&token.token, Token::Word(word) if word.quote_style.is_none() && ["to", "from"].iter().any(|other| word.value.eq_ignore_ascii_case(other)))
    });
    let Some(to) = to else { return tokens.unexpected("a query in brackets or the name of a table, and then `TO` and a file") };
    let (before, after) = tokens.rest().split_at(to);
    let mut after = Tokens::new(after);
    if after.take("from") {
        return unsupported("`COPY ... FROM`, because nothing is stored. Queries can read files right away, as in `SELECT * FROM 'a.csv'`");
    }
    after.expect("to")?;
    let mut before = Tokens::new(before);
    if before.peek().is_none() {
        return before.unexpected("a query in brackets or the name of a table");
    }
    // `a (x, y)`
    let first = before.rest();
    let columns = first.iter().position(|token| token.token == Token::LParen).filter(|at| *at > 0);
    if let Some(at) = columns {
        let is_end = |token: &&TokenWithSpan| !matches!(token.token, Token::Whitespace(_));
        let Some(last) = first.iter().rposition(|token| is_end(&token)).filter(|last| first[*last].token == Token::RParen) else {
            return Tokens::new(&first[at..]).unexpected("`TO`");
        };
        let word = |word: &str| TokenWithSpan::new(Token::make_keyword(word), first[0].span);
        return Ok(([&[word("SELECT")], &first[at + 1..last], &[word("FROM")], &first[..at]].concat(), after));
    }
    Ok((before.of_table_or_query(), after))
}
