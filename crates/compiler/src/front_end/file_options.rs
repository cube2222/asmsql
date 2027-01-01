//! Files with options, as in DuckDB:
//!
//! ```text
//! SELECT * FROM read_csv('logs/*.txt', delim = ';', nullstr = 'NA') AS l
//! ```
//!
//! Such a function becomes a table whose name is all of that. So nobody has to know about options, apart from whoever looks for the files of a table, and two of them with the same options are the
//! same table. Mistakes in the options are errors while parsing.
//!
//! Which functions and options there are is up to the [formats](FileFormat), apart from a few options that all of them have.

use super::{expression, formats, statement::{tokenized, with_syntax}, types, unsupported, walk::walk_mut};
use crate::{Comparison, Error, Expr, MomentPattern, ReadAs, Result, Type, Zone, moments::MomentFormat};
use extension::{FileFormat, GivenOption, Setting, WrongOption};
use sqlparser::ast::{self, BinaryOperator, FunctionArg, FunctionArgExpr, Ident, ObjectNamePart, TableAlias, TableFactor, UnaryOperator, VisitorMut};
use std::{ops::ControlFlow, sync::Arc};

/// All formats that there are.
pub type Formats<'a> = &'a [Arc<dyn FileFormat>];

/// The files of a table, and how to read them.
#[derive(Clone, Debug, PartialEq)]
pub struct FileSource {
    /// The [name](extension::Names::name) of their format.
    pub format: &'static str,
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
    /// Those of the format.
    pub own: Vec<GivenOption>,
}

/// The names of the options that all formats have.
const COMMON: [&str; 4] = ["compression", "filename", "hive_partitioning", "union_by_name"];

fn format_with(function: &str, formats: Formats) -> Option<Arc<dyn FileFormat>> {
    formats.iter().find(|format| format.names().functions.iter().any(|name| name.eq_ignore_ascii_case(function))).cloned()
}

/// The format of a file, going by the end of its name, which can also say how it's compressed.
fn format_of(path: &str, formats: Formats) -> Option<&'static str> {
    let path = without_query(path).to_lowercase();
    let without = [".gz", ".zst"].iter().find_map(|ending| path.strip_suffix(ending));
    let ending = without.unwrap_or(&path).rsplit_once('.')?.1;
    formats.iter().map(|format| format.names()).find(|names| names.endings.contains(&ending) && (without.is_none() || names.can_be_compressed)).map(|names| names.name)
}

/// Replaces all of these functions in a query.
pub(super) fn as_tables(query: &mut ast::Query, formats: Formats) -> Result<()> {
    struct Replace<'a>(Result<()>, Formats<'a>);
    impl VisitorMut for Replace<'_> {
        type Break = ();

        fn pre_visit_table_factor(&mut self, table: &mut TableFactor) -> ControlFlow<()> {
            self.0 = as_table(table, self.1);
            if self.0.is_err() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    let mut replace = Replace(Ok(()), formats);
    _ = walk_mut(query, &mut replace);
    replace.0
}

fn as_table(table: &mut TableFactor, formats: Formats) -> Result<()> {
    let (name, args, alias) = match &*table {
        TableFactor::Table { name, args: Some(ast::TableFunctionArgs { args, settings: None }), alias, with_ordinality: false, .. } => (name, args, alias),
        TableFactor::Function { name, args, alias, with_ordinality: false, .. } => (name, args, alias),
        _ => return Ok(()),
    };
    let [ObjectNamePart::Identifier(function)] = &name.0[..] else { return Ok(()) };
    let Some(format) = format_with(&function.value, formats) else { return Ok(()) };
    let source = FileSource::new(&function.value, &*format, args)?;
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    // If the options don't matter, it's the same as the path on its own.
    let own = match &source.paths[..] {
        [path] if source.options == FileOptions::default() && format_of(path, formats) == Some(source.format) => path.clone(),
        _ => format!("{}({})", function.value.to_lowercase(), args.join(", ")),
    };
    let alias = alias.clone().unwrap_or_else(|| TableAlias { explicit: true, name: Ident::new(function.value.to_lowercase()), columns: vec![], at: None });
    // It keeps its place, which says where a name was used.
    *table = named(Ident { value: own, quote_style: Some('"'), span: function.span }, alias)?;
    Ok(())
}

/// A table with this name, which a query calls by another one.
pub(super) fn named(name: Ident, alias: TableAlias) -> Result<TableFactor> {
    let sql = tokenized("SELECT * FROM x").and_then(with_syntax)?;
    let ast::SetExpr::Select(mut select) = *sql.body else { unreachable!("it's a `SELECT`") };
    let mut new = select.from.remove(0).relation;
    let TableFactor::Table { name: of_new, alias: of_alias, .. } = &mut new else { unreachable!("it's a table") };
    (*of_new, *of_alias) = (ast::ObjectName(vec![ObjectNamePart::Identifier(name)]), Some(alias));
    Ok(new)
}

/// A URL without what comes after its path: `https://example.com/x.csv?token=123`. Anything else stays the same.
pub fn without_query(name: &str) -> &str {
    let is_url = name.starts_with("https://") || name.starts_with("http://");
    name.split(['?', '#']).next().filter(|_| is_url).unwrap_or(name)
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
    pub fn of(table: &str, formats: Formats) -> Option<FileSource> {
        let function = table.split_once('(').and_then(|(function, _)| Some((function, format_with(function, formats)?)));
        let Some((function, format)) = function else {
            return Some(FileSource { format: format_of(table, formats)?, paths: vec![table.into()], options: FileOptions::default() });
        };
        let query = tokenized(&format!("SELECT * FROM {table}")).and_then(with_syntax).ok()?;
        let ast::SetExpr::Select(select) = &*query.body else { return None };
        match &select.from.first()?.relation {
            TableFactor::Table { args: Some(ast::TableFunctionArgs { args, .. }), .. } | TableFactor::Function { args, .. } => FileSource::new(function, &*format, args).ok(),
            _ => None,
        }
    }

    fn new(function: &str, format: &dyn FileFormat, args: &[FunctionArg]) -> Result<FileSource> {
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
        let names = format.names();
        let (mut options, mut given, mut own_args) = (FileOptions::default(), vec![], vec![]);
        for arg in args {
            let (Some(name), value) = arg? else { return unsupported(format!("`{function}` with a second path. Several of them are a list, as in `{function}(['a', 'b'])`")) };
            let own = names.options.iter().find(|(own, others)| *own == name || others.contains(&&name[..])).map(|(own, _)| *own);
            let Some(option) = own.or_else(|| COMMON.into_iter().find(|common| *common == name)) else {
                let all: Vec<&str> = names.options.iter().map(|(name, _)| *name).chain(COMMON).collect();
                return unsupported(format!("the option `{name}` of `{function}`. There are {}", all.join(", ")));
            };
            if given.contains(&option) {
                return unsupported(format!("`{function}` with `{option}` twice"));
            }
            given.push(option);
            let Some(setting) = setting(value) else { return wrong(function, (&name, value), "It has to be a constant") };
            if own.is_some() {
                options.own.push(GivenOption { name: option, setting });
                own_args.push((name, value));
            } else if let Err(why) = options.set(option, setting) {
                return wrong(function, (&name, value), why);
            }
        }
        if let Err(WrongOption { number, why }) = format.check(&options.own) {
            let (name, value) = &own_args[number];
            return wrong(function, (name, value), &why);
        }
        Ok(FileSource { format: names.name, paths, options })
    }
}

fn wrong<T>(function: &str, (name, value): (&str, &ast::Expr), why: &str) -> Result<T> {
    unsupported(format!("`{name} = {value}` in `{function}`. {why}"))
}

impl FileOptions {
    /// One of the options that all formats have.
    fn set(&mut self, option: &str, setting: Setting) -> std::result::Result<(), &'static str> {
        const YES_OR_NO: &str = "It's `true` or `false`";
        let is_set = setting.as_bool();
        match option {
            // The first bytes of a file say how it's compressed.
            "compression" => {
                let is_known = |name: &str| ["auto", "auto_detect", "none", "uncompressed", "gzip", "zstd", "snappy"].contains(&&name.to_lowercase()[..]);
                return if matches!(&setting, Setting::Text(name) if is_known(name)) { Ok(()) } else { Err("There are gzip and zstd") };
            }
            "filename" => {
                self.file_name = match setting {
                    Setting::Text(name) if is_set.is_none() => Some(name),
                    _ => is_set.ok_or(YES_OR_NO)?.then(|| "filename".into()),
                }
            }
            "hive_partitioning" => self.folders = Some(is_set.ok_or(YES_OR_NO)?),
            "union_by_name" => self.by_name = Some(is_set.ok_or(YES_OR_NO)?),
            _ => unreachable!("these are all of them"),
        }
        Ok(())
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

/// What a query makes of a column that the reader only returns like this. It's an error if there's no such cast.
pub fn value_read_as(read_as: &ReadAs, column: Expr) -> Result<Expr> {
    let ReadAs { nulls, format, ty } = read_as;
    let with_null = |value: Expr, null: &Vec<u8>| -> Result<Expr> { Ok(Expr::case(types::compare(Comparison::Eq, column.clone(), Expr::text(null))?, Expr::null(column.ty), value)) };
    let value = nulls.iter().try_fold(column.clone(), with_null)?;
    match format {
        Some(MomentPattern { format, zone }) => types::cast(Expr::moment(value, Arc::new(moment_format(format, *ty == Type::Date, *zone)?)), *ty),
        // Without its quotes.
        None if (value.ty, *ty) == (Type::Json, Type::Text) => Ok(types::text_of_json(value)),
        None => types::cast(value, *ty),
    }
}

/// A format as in C, such as `%d.%m.%Y`, for dates or for timestamps. The latter have a time zone or nanoseconds if the format does.
pub fn moment_format(format: &str, is_date: bool, zone: Zone) -> Result<MomentFormat> {
    formats::moment_format(format, is_date, zone)
}
