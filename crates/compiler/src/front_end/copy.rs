//! `COPY ... TO 'file'`: writes the rows of a query to a file.
//!
//! For CSV and JSON, that's a query that returns a line of the file for each row:
//!
//! ```text
//! COPY (SELECT a, s FROM t) TO 'x.csv'     →    SELECT a || ',' || csv(s) || '\n' FROM (SELECT a, s FROM t)
//! COPY (SELECT a, s FROM t) TO 'x.json'    →    SELECT json_object('a', a, 's', s) || '\n' FROM (SELECT a, s FROM t)
//! ```

use super::{making_json, script::Tokens, types, unsupported};
use crate::{CsvField, Expr, Facts, Origin, Plan, Program, Query, Replace, Result, TextFunction, Type, lists::values_of, print::grouped};
use sqlparser::tokenizer::{Token, TokenWithSpan};
use std::collections::HashSet;

/// Where the rows of a query go.
#[derive(Clone, Debug, PartialEq)]
pub struct CopyTo {
    pub file: String,
    pub format: CopyFormat,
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
    /// With Snappy, unless that hardly makes a column smaller.
    pub is_compressed: bool,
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
struct Given(Vec<(String, Option<String>)>);

impl Given {
    /// `(FORMAT csv, HEADER)`, also after `WITH`. Everything has to be used up after that.
    fn parse(mut tokens: Tokens) -> Result<Given> {
        let mut given: Vec<(String, Option<String>)> = vec![];
        let is_expected = tokens.take("with");
        if !tokens.take_token(&Token::LParen) {
            return if is_expected || tokens.peek().is_some() { tokens.unexpected("options in brackets, such as `(FORMAT csv)`") } else { Ok(Given(given)) };
        }
        loop {
            let name = tokens.name()?.value.to_lowercase();
            if given.iter().any(|(other, _)| *other == name) {
                return unsupported(format!("the option `{}` twice", name.to_uppercase()));
            }
            let value = match tokens.peek().map(|token| &token.token) {
                None | Some(Token::Comma | Token::RParen) => None,
                Some(Token::Word(word)) => Some(word.value.clone()),
                Some(Token::Number(number, _)) => Some(number.clone()),
                Some(Token::SingleQuotedString(text) | Token::EscapedStringLiteral(text)) => Some(text.clone()),
                Some(_) => return tokens.unexpected("the value of an option"),
            };
            if value.is_some() {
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
        if tokens.peek().is_some() { tokens.unexpected("the end of the statement") } else { Ok(Given(given)) }
    }

    /// Takes the value of an option, if it's there.
    fn text(&mut self, names: &[&str]) -> Result<Option<String>> {
        let Some(at) = self.0.iter().position(|(name, _)| names.contains(&&name[..])) else { return Ok(None) };
        let (name, value) = self.0.remove(at);
        value.map(Some).map_or_else(|| unsupported(format!("the option `{}` without a value", name.to_uppercase())), Ok)
    }

    /// The same for one that's on if there's no value.
    fn switch(&mut self, name: &str) -> Result<Option<bool>> {
        let Some(at) = self.0.iter().position(|(other, _)| other == name) else { return Ok(None) };
        match self.0.remove(at).1.map(|value| value.to_lowercase()).as_deref() {
            None | Some("true" | "on" | "1") => Ok(Some(true)),
            Some("false" | "off" | "0") => Ok(Some(false)),
            Some(other) => unsupported(format!("`{other}` for the option `{}`, which can be true or false", name.to_uppercase())),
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
            Some((name, _)) => unsupported(format!("the option `{}` for {format}. Those that exist are {others}", name.to_uppercase())),
            None => Ok(()),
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
        let mut given = Given::parse(tokens)?;
        let ending = file.rsplit_once('.').map_or("", |(_, ending)| ending);
        let format = match given.text(&["format"])? {
            Some(format) => format.to_lowercase(),
            None => match ending {
                "csv" | "tsv" => "csv".into(),
                "json" | "jsonl" | "ndjson" => "json".into(),
                "parquet" => "parquet".into(),
                _ => return unsupported(format!("`COPY` to `{file}`, because its ending doesn't say which format it should have. An option can: `(FORMAT csv)`, `(FORMAT json)` or `(FORMAT parquet)`")),
            },
        };
        let format = match &format[..] {
            "csv" => {
                let delimiter = given.character(&["delimiter", "delim", "sep"])?.unwrap_or(if ending == "tsv" { b'\t' } else { b',' });
                let quote = given.character(&["quote"])?.unwrap_or(b'"');
                let null = given.text(&["null", "nullstr"])?.unwrap_or_default().into_bytes();
                let has_header = given.switch("header")?.unwrap_or(true);
                given.end("CSV files", "`HEADER`, `DELIMITER`, `QUOTE` and `NULL`")?;
                if delimiter == quote {
                    return unsupported("the same character for the options `DELIMITER` and `QUOTE`");
                }
                if null.iter().any(|byte| [delimiter, quote, b'\n', b'\r'].contains(byte)) {
                    return unsupported("a delimiter, a quote or a line break in the option `NULL`");
                }
                CopyFormat::Csv(CsvOptions { delimiter, quote, null, has_header })
            }
            "json" => {
                given.end("JSON files", "only `FORMAT`")?;
                CopyFormat::Json
            }
            "parquet" => {
                let is_compressed = match given.text(&["compression", "codec"])?.map(|name| name.to_lowercase()).as_deref() {
                    None | Some("snappy") => true,
                    Some("none" | "uncompressed") => false,
                    Some(other) => return unsupported(format!("`{other}` for the option `COMPRESSION`, which can be `snappy` or `none`")),
                };
                let row_group = match given.text(&["row_group_size"])? {
                    None => USUAL_ROW_GROUP,
                    Some(rows) => match rows.parse() {
                        Ok(rows @ 1..=MOST_IN_ROW_GROUP) => rows,
                        _ => return unsupported(format!("`{rows}` for the option `ROW_GROUP_SIZE`, which is a number of rows, and at most 100 million")),
                    },
                };
                given.end("Parquet files", "`COMPRESSION` and `ROW_GROUP_SIZE`")?;
                CopyFormat::Parquet(ParquetOptions { is_compressed, row_group })
            }
            other => return unsupported(format!("writing files with the format `{other}`")),
        };
        Ok(CopyTo { file, format })
    }

    /// Whether the rows go where results do as well.
    pub fn is_output(&self) -> bool {
        self.file == "/dev/stdout"
    }

    /// The program for a file. For CSV and JSON, its result is a line for each row, and this also returns what comes before the first one.
    pub fn rows(&self, mut program: Program) -> Result<(Program, Vec<u8>)> {
        let root = &mut program.queries[program.root];
        let (names, columns) = (different(&root.names), root.all_columns());
        if let CopyFormat::Parquet(_) = self.format {
            root.names = names;
            return Ok((program, vec![]));
        }
        let types: Vec<Type> = columns.iter().map(|column| column.ty).collect();
        let columns = types.iter().zip(&columns).enumerate().map(|(number, (ty, column))| if types::is_null(column) { Expr::null(*ty) } else { Expr::column(number, *ty) }).collect();
        let (line, start) = match &self.format {
            CopyFormat::Csv(options) => (options.line(columns)?, if options.has_header { options.header(&names) } else { vec![] }),
            _ => (json_line(names, columns)?, vec![]),
        };
        let facts = Facts::unknown(types);
        let plan = Plan::Project { input: Box::new(Plan::Scan { origin: Origin::Query(program.root), facts }), columns: vec![line] };
        program.root = program.queries.len();
        program.queries.push(Query::new(plan, vec!["line".into()]));
        Ok((program, start))
    }

    /// For people.
    pub fn describe(&self) -> String {
        let character = |byte: u8| if byte == b'\t' { "a tab".into() } else { format!("`{}`", byte as char) };
        let format = match &self.format {
            CopyFormat::Csv(options) => format!("CSV with {} between the values, and {} header", character(options.delimiter), if options.has_header { "a" } else { "no" }),
            CopyFormat::Json => "JSON with an object in each line".into(),
            CopyFormat::Parquet(options) => format!("Parquet with {} rows in each row group, {}", grouped(options.row_group), if options.is_compressed { "compressed with Snappy where that helps" } else { "without compression" }),
        };
        format!("write the rows to {} as {format}", self.file)
    }
}

/// As in DuckDB, later columns with the same name get another one, such as `a_1`. Otherwise, nobody could read them by their names.
fn different(names: &[String]) -> Vec<String> {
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
    let has_json = columns.iter().any(|column| {
        let mut ty = column.ty;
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
    if ["select", "from", "with", "values"].iter().any(|word| tokens.is_next(word)) {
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
