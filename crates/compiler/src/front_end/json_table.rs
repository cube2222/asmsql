//! JSON as a table whose columns have names and types. All ways to write that become a subquery over `unnest`, which is merged into the join again:
//!
//! ```text
//! FROM t, jsonb_to_recordset(t.items) AS x (sku TEXT, n INT)
//! FROM t, JSON_TABLE(t.items, '$[*]' COLUMNS (sku TEXT PATH '$.sku', n INT PATH '$.n')) AS x
//! FROM t, LATERAL (SELECT CAST(item->>'sku' AS TEXT) AS sku, CAST(item->>'n' AS INT) AS n FROM unnest(t.items) AS u (item)) AS x
//! ```

use super::{statement::{tokenized, with_syntax}, walk::walk_mut};
use crate::{JsonFunction, json_values::{Form, path}};
use sqlparser::{
    ast::{self, DataType, FunctionArg, FunctionArgExpr, Ident, JsonTableColumn, JsonTableColumnErrorHandling, SetExpr, Spanned, TableAlias, TableFactor, VisitorMut},
    tokenizer::Span,
};
use std::ops::ControlFlow;

/// The names within the subquery, which nobody else has by chance. The last one stands for the JSON.
const ITEM: &str = r#""an item of the JSON""#;
const PLACE: &str = r#""the place of the item""#;
const JSON: &str = r#""the JSON""#;

/// Replaces such a table. If something about it isn't supported, it stays as it is, and is an error later.
pub fn as_subquery(table: &mut TableFactor) {
    let new = match table {
        TableFactor::Table { name, alias: Some(alias), args: Some(ast::TableFunctionArgs { args, settings: None }), with_ordinality: false, .. } => with_types(name, args, alias),
        TableFactor::Function { name, args, alias: Some(alias), with_ordinality: false, .. } => with_types(name, args, alias),
        TableFactor::JsonTable { json_expr, json_path, columns, alias } => json_table(json_path, columns).and_then(|sql| subquery(&sql, json_expr, alias.clone())),
        _ => None,
    };
    if let Some(new) = new {
        *table = new;
    }
}

/// `jsonb_to_recordset(x) AS t (a INT, b TEXT)`, and `jsonb_to_record` for a single object. The columns are the fields with these names.
fn with_types(name: &ast::ObjectName, args: &[FunctionArg], alias: &TableAlias) -> Option<TableFactor> {
    let name = name.to_string().to_lowercase();
    let from = match name.strip_prefix("jsonb_").or_else(|| name.strip_prefix("json_"))? {
        "to_recordset" => format!(" FROM unnest(CAST({JSON} AS JSON)) AS u ({ITEM})"),
        "to_record" => String::new(),
        _ => return None,
    };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(json))] = args else { return None };
    let item = if from.is_empty() { format!("CAST({JSON} AS JSON)") } else { ITEM.into() };
    let column = |column: &ast::TableAliasColumnDef| {
        let (name, ty) = (&column.name, column.data_type.as_ref()?);
        let arrow = if has_parts(ty) { "->" } else { "->>" };
        Some(format!("CAST({item}{arrow}{} AS {ty}) AS {}", quoted(&name.value), named(name)))
    };
    let columns = alias.columns.iter().map(column).collect::<Option<Vec<String>>>().filter(|columns| !columns.is_empty())?;
    subquery(&format!("SELECT {}{from}", columns.join(", ")), json, Some(TableAlias { columns: vec![], ..alias.clone() }))
}

fn json_table(of_rows: &ast::ValueWithSpan, columns: &[JsonTableColumn]) -> Option<String> {
    let of_rows = text_of(of_rows)?;
    let columns: Vec<String> = columns.iter().map(column_of_table).collect::<Option<_>>()?;
    let has_several = JsonFunction { path: path(&of_rows).ok()?.into(), form: Form::Json }.has_several();
    let of_rows = quoted(&of_rows);
    // A path to a single value has one row, also if that's an array.
    let rows = if has_several { format!("json_extract({JSON}, {of_rows})") } else { format!("CASE WHEN json_exists({JSON}, {of_rows}) THEN [json_extract({JSON}, {of_rows})] END") };
    Some(format!("SELECT {} FROM unnest({rows}) WITH ORDINALITY AS u ({ITEM}, {PLACE})", columns.join(", ")))
}

/// What isn't there, or can't be converted, is null.
fn column_of_table(column: &JsonTableColumn) -> Option<String> {
    let column = match column {
        JsonTableColumn::Named(column) => column,
        JsonTableColumn::ForOrdinality(name) => return Some(format!("{PLACE} AS {}", named(name))),
        JsonTableColumn::Nested(_) => return None,
    };
    if ![&column.on_empty, &column.on_error].iter().all(|handling| matches!(handling, None | Some(JsonTableColumnErrorHandling::Null))) {
        return None;
    }
    let (ty, path) = (&column.r#type, quoted(&text_of(&column.path)?));
    let value = match ty {
        _ if column.exists => format!("CAST(json_exists({ITEM}, {path}) AS {ty})"),
        ty if is_text(ty) => format!("json_value({ITEM}, {path})"),
        ty if has_parts(ty) => format!("TRY_CAST(json_extract({ITEM}, {path}) AS {ty})"),
        ty => format!("TRY_CAST(json_extract_string({ITEM}, {path}) AS {ty})"),
    };
    Some(format!("{value} AS {}", named(&column.name)))
}

fn is_text(ty: &DataType) -> bool {
    matches!(ty, DataType::Text | DataType::Varchar(_) | DataType::Char(_) | DataType::Character(_) | DataType::CharacterVarying(_) | DataType::CharVarying(_) | DataType::String(_))
}

/// Whether its values stay JSON, or are read from an array.
fn has_parts(ty: &DataType) -> bool {
    matches!(ty, DataType::JSON | DataType::JSONB | DataType::Array(_))
}

fn text_of(value: &ast::ValueWithSpan) -> Option<String> {
    if let ast::Value::SingleQuotedString(text) = &value.value { Some(text.clone()) } else { None }
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn named(name: &Ident) -> String {
    format!("\"{}\"", name.value.replace('"', "\"\""))
}

/// A subquery that uses this in place of [`JSON`].
fn subquery(sql: &str, json: &ast::Expr, alias: Option<TableAlias>) -> Option<TableFactor> {
    struct Put<'a> {
        json: &'a ast::Expr,
        place: Span,
    }
    impl VisitorMut for Put<'_> {
        type Break = ();

        fn post_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
            if matches!(expr, ast::Expr::Identifier(name) if name.to_string() == JSON) {
                *expr = ast::Expr::Nested(Box::new(self.json.clone()));
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
            // Subqueries are told apart by that.
            if let SetExpr::Select(select) = &mut *query.body {
                select.select_token.0.span = self.place;
            }
            ControlFlow::Continue(())
        }
    }
    let mut query = with_syntax(tokenized(sql).ok()?).ok()?;
    _ = walk_mut(&mut *query, &mut Put { json, place: json.span() });
    Some(TableFactor::Derived { lateral: true, subquery: query, alias, sample: None })
}
