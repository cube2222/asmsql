//! What the server knows about tables. Everything about all tables of a statement comes with a single round trip.
//!
//! Some of it is certain, as long as it's from the same snapshot as the rows, and some of it is only an estimate. These two stay apart, because an estimate may decide about what's faster, but never about
//! what's in the result.

use crate::{Column, Connection, Error, Format, Parameter, Query, Result, Table, types::quoted};
use extension::Listed;
use std::collections::BTreeMap;

/// How a table is called in a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    /// Without one, the server looks into the schemas of its `search_path`.
    pub schema: Option<String>,
    pub table: String,
}

/// A table, a view, or anything else that has rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Relation {
    pub schema: String,
    pub name: String,
    pub kind: RelationKind,
    /// What's read if it isn't this name: a [query](RelationKind::Query).
    pub from: Option<String>,
    pub columns: Vec<RemoteColumn>,
    pub indexes: Vec<Index>,
    /// `None` if it can't be read in ranges of pages.
    pub pages: Option<Pages>,
    pub estimated_rows: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationKind {
    Table,
    /// Its rows are in other tables, which are called partitions.
    Partitioned,
    MaterializedView,
    View,
    /// Its rows are on another server.
    Foreign,
    /// What somebody has written themselves. To us, it's a view without a name.
    Query,
}

/// How much there is on the disk. That's certain, because later rows can't be seen in our snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pages {
    /// Of the largest partition, or of the table itself. A condition about pages is about those of each partition.
    pub most: u64,
    pub all: u64,
    /// No page has more rows than this.
    pub rows: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteColumn {
    pub name: String,
    pub ty: RemoteType,
    /// In which order texts are.
    pub order: Order,
    /// Whether it's certain that there are no nulls.
    pub is_never_null: bool,
    pub can_read: bool,
    pub estimates: Option<Estimates>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// That of their bytes, as in our engine.
    Bytes,
    /// Another one, or nobody knows. It usually depends on a language. But two texts are only equal if their bytes are.
    Other,
    /// The same, and texts with other bytes can be equal, such as `Anna` and `anna`.
    Loose,
}

/// A type as the server knows it. If it's a domain, it's the one below that.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteType {
    /// Its number in `pg_type`, and something more about it, such as the digits of a `numeric`. -1 if there's nothing.
    pub number: u32,
    pub modifier: i32,
    pub is_enum: bool,
    /// The type of the values if it's an array.
    pub values: Option<Box<RemoteType>>,
    /// As it's shown to people, such as `numeric(15,2)`.
    pub name: String,
    /// For a `numeric` that doesn't say how many digits come after the point: the most of them that the statistics have seen.
    pub seen_scale: Option<u8>,
}

/// From the last `ANALYZE`, and only from some of the rows. So anything can be different by now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Estimates {
    /// Which part of the rows, from 0 to 1.
    pub nulls: f64,
    /// How many different values there are. If it's negative, that's a part of the number of rows: -1 if all of them are different.
    pub different: f64,
    /// Which part of the rows has the most common one. With 0, none is common.
    pub most_common: f64,
    /// Their size in bytes.
    pub width: f64,
    /// How similar the order of the values is to that of the rows, from -1 to 1. With 1, the smallest ones come first.
    pub order: Option<f64>,
    /// The smallest and the largest value that was seen, as text, for numbers and moments. There are none if all values are common ones.
    pub ends: Option<[String; 2]>,
    /// The most common values, in the same way.
    pub common: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    /// Such as `btree`.
    pub method: String,
    /// Which columns it has, as numbers in [`Relation::columns`]. `None` for an expression.
    pub columns: Vec<Option<usize>>,
    /// Whether it's certain that no two rows have the same values, unless one of them is null.
    pub is_unique: bool,
    pub is_primary: bool,
    /// Whether some of the rows aren't in it.
    pub is_partial: bool,
}

/// Everything that somebody can read, apart from what belongs to the server. Partitions are read with the table that they're a part of.
pub const LISTED: &str = "
SELECT n.nspname, c.relname, c.relkind FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'm', 'v', 'f') AND NOT c.relispartition AND n.nspname <> 'information_schema' AND n.nspname !~ '^pg_'
    AND has_schema_privilege(n.oid, 'USAGE') AND has_any_column_privilege(c.oid, 'SELECT')
ORDER BY n.nspname, c.relname";

/// The answer to that.
pub fn listed(answer: &Table) -> Result<Vec<Listed>> {
    let row = |row: &Vec<Option<Vec<u8>>>| {
        let mut row = Row(row.iter());
        let name = vec![row.text()?.to_string(), row.text()?.to_string()];
        let kind = match kind_of(row.text()?)? {
            RelationKind::View => "view",
            RelationKind::MaterializedView => "materialized view",
            RelationKind::Foreign => "foreign table",
            RelationKind::Table | RelationKind::Partitioned | RelationKind::Query => "table",
        };
        Ok(Listed { name, kind })
    };
    answer.rows.iter().map(row).collect()
}

/// Finds the tables. If there's none with the same capital letters, one with small letters is fine as well, because that's what the server makes of names without quotes. `children` are all partitions, and the
/// partitions of these.
const FOUND: &str = "
WITH RECURSIVE wanted AS (
    SELECT * FROM unnest($1::text[], $2::text[]) WITH ORDINALITY AS w(schema, name, number)
), found AS (
    SELECT DISTINCT ON (w.number) w.number, c.oid, n.nspname, c.relname, c.relkind, c.relhassubclass
    FROM wanted w JOIN pg_catalog.pg_class c ON c.relname IN (w.name, lower(w.name)) JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind IN ('r', 'p', 'm', 'v', 'f') AND CASE WHEN w.schema IS NULL THEN pg_catalog.pg_table_is_visible(c.oid) ELSE n.nspname IN (w.schema, lower(w.schema)) END
    ORDER BY w.number, c.relname = w.name DESC, n.nspname = w.schema DESC NULLS LAST
), children AS (
    SELECT number, oid FROM found UNION ALL SELECT p.number, i.inhrelid FROM children p JOIN pg_catalog.pg_inherits i ON i.inhparent = p.oid
)";

/// Only tables that are stored in the usual way have pages, and ranges of them need version 14. The access method has the number 2, and there was none before version 12.
const TABLES: &str = "
SELECT f.number, f.nspname, f.relname, f.relkind, has_schema_privilege(n.oid, 'USAGE') AND has_any_column_privilege(f.oid, 'SELECT'),
    current_setting('server_version_num')::int >= 140000 AND bool_and(c.relkind = 'p' OR c.relkind IN ('r', 'm') AND c.relam IN (0, 2)),
    max(s.pages), sum(s.pages), (current_setting('block_size')::int - 24) / 28,
    sum(c.reltuples) FILTER (WHERE c.reltuples >= 0 AND c.relkind <> 'p')
FROM found f JOIN pg_catalog.pg_namespace n ON n.nspname = f.nspname JOIN children k USING (number) JOIN pg_catalog.pg_class c ON c.oid = k.oid
    CROSS JOIN LATERAL (SELECT CASE WHEN c.relkind IN ('r', 'm') THEN pg_relation_size(c.oid) / current_setting('block_size')::int END AS pages) s
GROUP BY f.number, f.nspname, f.relname, f.relkind, n.oid, f.oid";

/// `NOT NULL` is only certain if somebody has checked it: not for tables on other servers, and since version 18, a constraint can say that it wasn't. In a table that others inherit from without being its
/// partitions, these can have nulls.
const COLUMNS: &str = "
SELECT f.number, a.attnum, a.attname,
    a.attnotnull AND f.relkind IN ('r', 'p', 'm') AND NOT (f.relkind = 'r' AND f.relhassubclass)
        AND NOT EXISTS (SELECT FROM pg_catalog.pg_constraint x WHERE x.conrelid = a.attrelid AND x.contype = 'n' AND NOT x.convalidated AND a.attnum = ANY (x.conkey)),
    has_column_privilege(a.attrelid, a.attnum, 'SELECT'),
    (
        -- Versions have different columns here, and as JSON, one that's missing is null. The provider is `b` for those that PostgreSQL brings itself, which all go by the numbers of the characters.
        SELECT CASE
            WHEN of_collation ->> 'collisdeterministic' = 'false' THEN 'loose'
            WHEN CASE o.collprovider
                WHEN 'd' THEN of_database ->> 'datlocprovider' = 'b' OR coalesce(of_database ->> 'datlocprovider', 'c') = 'c' AND d.datcollate IN ('C', 'POSIX')
                ELSE o.collprovider = 'b' OR o.collname IN ('C', 'POSIX')
            END THEN 'bytes'
            ELSE 'other'
        END
        FROM pg_catalog.pg_collation o, pg_catalog.pg_database d, LATERAL (SELECT to_jsonb(d), to_jsonb(o)) j(of_database, of_collation)
        WHERE o.oid = a.attcollation AND d.datname = current_database()
    ),
    t.oid, base.modifier, t.typtype, format_type(t.oid, base.modifier),
    -- With several dimensions, it's read as text, so then it has no values of its own.
    CASE WHEN a.attndims < 2 THEN v.oid END, v.typtype, format_type(v.oid, base.modifier),
    CASE WHEN t.oid = 1700 AND base.modifier < 0 THEN s.histogram_bounds::text END,
    s.null_frac, s.n_distinct, s.most_common_freqs[1], s.avg_width, s.correlation,
    bounds.of[1], bounds.of[array_upper(bounds.of, 1)],
    CASE WHEN t.typcategory IN ('N', 'D', 'B') AND t.oid <> 790 THEN s.most_common_vals::text END
FROM found f JOIN pg_catalog.pg_attribute a ON a.attrelid = f.oid AND a.attnum > 0 AND NOT a.attisdropped
    CROSS JOIN LATERAL (
        WITH RECURSIVE base AS (
            SELECT a.atttypid AS oid, a.atttypmod AS modifier, 0 AS depth
            UNION ALL SELECT d.typbasetype, d.typtypmod, base.depth + 1 FROM base JOIN pg_catalog.pg_type d ON d.oid = base.oid AND d.typtype = 'd'
        ) SELECT * FROM base ORDER BY depth DESC LIMIT 1
    ) base JOIN pg_catalog.pg_type t ON t.oid = base.oid
    LEFT JOIN pg_catalog.pg_type v ON v.oid = t.typelem AND t.typcategory = 'A' AND t.typlen = -1 AND t.typsend::text = 'array_send'
    -- An offset keeps these two as they are here. Otherwise, the server would go through the statistics of all tables, and calculate the bounds several times.
    LEFT JOIN LATERAL (SELECT * FROM pg_catalog.pg_stats p WHERE p.schemaname = f.nspname AND p.tablename = f.relname AND p.attname = a.attname AND p.inherited = f.relhassubclass OFFSET 0) s ON true
    CROSS JOIN LATERAL (SELECT CASE WHEN t.typcategory IN ('N', 'D', 'B') AND t.oid <> 790 THEN s.histogram_bounds::text::text[] END AS of OFFSET 0) bounds
ORDER BY f.number, a.attnum";

const INDEXES: &str = "
SELECT f.number, m.amname, i.indkey::text, i.indnkeyatts, i.indisunique AND i.indimmediate AND NOT (f.relkind = 'r' AND f.relhassubclass), i.indisprimary, i.indpred IS NOT NULL
FROM found f JOIN pg_catalog.pg_index i ON i.indrelid = f.oid AND i.indisvalid AND i.indislive JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid JOIN pg_catalog.pg_am m ON m.oid = c.relam
ORDER BY f.number, i.indexrelid";

/// The queries for some tables, with their parameters.
pub struct Questions {
    sql: [String; 3],
    names: [String; 2],
}

impl Questions {
    pub fn new(names: &[Name]) -> Questions {
        let list = |texts: Vec<Option<&str>>| {
            let texts: Vec<String> = texts.into_iter().map(|text| text.map_or("NULL".into(), |text| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"")))).collect();
            format!("{{{}}}", texts.join(","))
        };
        let names = [list(names.iter().map(|name| name.schema.as_deref()).collect()), list(names.iter().map(|name| Some(&name.table[..])).collect())];
        Questions { sql: [TABLES, COLUMNS, INDEXES].map(|sql| format!("{FOUND}{sql}")), names }
    }

    pub fn parameters(&self) -> [Parameter<'_>; 2] {
        self.names.each_ref().map(|names| Parameter { ty: 0, format: Format::Text, value: Some(names.as_bytes()) })
    }

    /// They return three results, for [`relations`].
    pub fn queries<'a>(&'a self, parameters: &'a [Parameter<'a>]) -> [Query<'a>; 3] {
        self.sql.each_ref().map(|sql| Query { parameters, ..Query::new(sql).as_text() })
    }
}

/// How many digits come after the point of a `numeric` that's calculated. An average of whole numbers has 16, and a third has 20.
const CALCULATED_SCALE: u8 = 20;

/// The numbers of usual arrays in `pg_type`, and of their values. They are the same on all servers.
const ARRAYS: [(u32, u32); 18] = [
    (1000, 16), (1001, 17), (1005, 21), (1007, 23), (1016, 20), (1021, 700), (1022, 701), (1009, 25), (1015, 1043), (1182, 1082), (1183, 1083), (1115, 1114), (1185, 1184), (1187, 1186), (1231, 1700), (2951, 2950),
    (199, 114), (3807, 3802),
];

/// What makes a query a part of another one. It can end with a semicolon, and with a comment after that.
fn in_parentheses(text: &str) -> String {
    let text = text.trim_end();
    format!("({}\n)", text.strip_suffix(';').unwrap_or(text))
}

/// Asks which columns a query has, without running it, and about how many rows.
pub fn questions_about(text: &str) -> [String; 2] {
    let query = in_parentheses(text);
    [format!("SELECT * FROM {query} AS q LIMIT 0"), format!("EXPLAIN SELECT * FROM {query} AS q")]
}

/// A query as something that can be read, given what the server says about its columns. Several of these can have the same name, or a strange one such as `?column?`. So they get others here, and the first ones are
/// returned as well.
pub fn relation_of(text: &str, columns: &[Column], estimated_rows: Option<f64>) -> (Relation, Vec<String>) {
    let of_type = |number: u32, modifier: i32| {
        let name = if number == 1700 { "numeric" } else { "value" };
        RemoteType { number, modifier, is_enum: false, values: None, name: name.into(), seen_scale: Some(CALCULATED_SCALE) }
    };
    let names: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
    let mut all: Vec<RemoteColumn> = vec![];
    for (number, Column { name, ty, modifier, .. }) in columns.iter().enumerate() {
        let is_taken = |name: &str| names[..number].iter().any(|other| other == name) || all.iter().any(|other| other.name == name);
        let mut name = name.clone();
        let mut next = number;
        while is_taken(&name) {
            name = format!("column {next}");
            next += 1;
        }
        let values = ARRAYS.iter().find(|(array, _)| array == ty).map(|(_, value)| Box::new(of_type(*value, *modifier)));
        // Nobody says which collation it has, so texts could be equal that have different bytes.
        all.push(RemoteColumn { name, ty: RemoteType { values, ..of_type(*ty, *modifier) }, order: Order::Loose, is_never_null: false, can_read: true, estimates: None });
    }
    let list = all.iter().map(|column| quoted(&column.name)).collect::<Vec<_>>().join(", ");
    let from = format!("{} AS q ({list})", in_parentheses(text));
    let relation = Relation { schema: String::new(), name: "postgres_query".into(), kind: RelationKind::Query, from: Some(from), columns: all, indexes: vec![], pages: None, estimated_rows };
    (relation, names)
}

/// The values of a row, as text.
struct Row<'a>(std::slice::Iter<'a, Option<Vec<u8>>>);

fn unexpected() -> Error {
    Error::Broken("its answer about a table has another form".into())
}

impl<'a> Row<'a> {
    fn optional(&mut self) -> Result<Option<&'a str>> {
        let value = self.0.next().ok_or_else(unexpected)?;
        value.as_deref().map(|value| str::from_utf8(value).map_err(|_| unexpected())).transpose()
    }

    fn text(&mut self) -> Result<&'a str> {
        self.optional()?.ok_or_else(unexpected)
    }

    fn number<T: std::str::FromStr>(&mut self) -> Result<T> {
        self.text()?.parse().map_err(|_| unexpected())
    }

    fn optional_number<T: std::str::FromStr>(&mut self) -> Result<Option<T>> {
        self.optional()?.map(|text| text.parse().map_err(|_| unexpected())).transpose()
    }

    fn is_true(&mut self) -> Result<bool> {
        Ok(self.text()? == "t")
    }
}

/// All rows of a result by the table that they are about.
fn by_table(table: &Table) -> Result<BTreeMap<usize, Vec<Row<'_>>>> {
    let mut all: BTreeMap<usize, Vec<Row>> = BTreeMap::new();
    for row in &table.rows {
        let mut row = Row(row.iter());
        all.entry(row.number()?).or_default().push(row);
    }
    Ok(all)
}

/// Makes the tables out of the three results of [`Questions::queries`], in the order of their names. It's an error if one isn't there, or can't be read.
pub fn relations(names: &[Name], results: &[Table]) -> Result<Vec<Relation>> {
    let [tables, columns, indexes] = results else { return Err(unexpected()) };
    let (mut tables, mut columns, mut indexes) = (by_table(tables)?, by_table(columns)?, by_table(indexes)?);
    names.iter().zip(1..).map(|(name, number)| {
        let Some(mut row) = tables.remove(&number).and_then(|mut rows| rows.pop()) else { return Err(missing(name)) };
        relation(&mut row, columns.remove(&number).unwrap_or_default(), indexes.remove(&number).unwrap_or_default())
    }).collect()
}

fn missing(name: &Name) -> Error {
    Error::Table(match &name.schema {
        Some(schema) => format!("there's no table `{schema}.{}` in PostgreSQL", name.table),
        None => format!("there's no table `{0}` in PostgreSQL, at least not in the schemas of its `search_path`. With the schema, it's `public.{0}`", name.table),
    })
}

fn kind_of(letter: &str) -> Result<RelationKind> {
    Ok(match letter {
        "r" => RelationKind::Table,
        "p" => RelationKind::Partitioned,
        "m" => RelationKind::MaterializedView,
        "v" => RelationKind::View,
        "f" => RelationKind::Foreign,
        _ => return Err(unexpected()),
    })
}

fn relation(row: &mut Row, columns: Vec<Row>, indexes: Vec<Row>) -> Result<Relation> {
    let (schema, name, kind, can_read) = (row.text()?.to_string(), row.text()?.to_string(), row.text()?, row.is_true()?);
    if !can_read {
        return Err(Error::Table(format!("we may not read `{schema}.{name}` in PostgreSQL. `GRANT SELECT` on the table, and `GRANT USAGE` on its schema, would allow it")));
    }
    let kind = kind_of(kind)?;
    let has_pages = row.is_true()?;
    let (most, all, rows) = (row.optional_number()?, row.optional_number()?, row.number()?);
    // Without any partitions, there's nothing to read.
    let pages = has_pages.then_some(Pages { most: most.unwrap_or(0), all: all.unwrap_or(0), rows });
    let estimated_rows = row.optional_number()?;
    let (mut found, mut numbers) = (vec![], vec![]);
    for mut row in columns {
        numbers.push(row.number::<i32>()?);
        found.push(column(&mut row, matches!(kind, RelationKind::View | RelationKind::MaterializedView))?);
    }
    let indexes = indexes.into_iter().map(|mut row| {
        let (method, places, keys) = (row.text()?.to_string(), row.text()?, row.number()?);
        let columns = places.split_whitespace().take(keys).map(|place| place.parse().map(|place: i32| numbers.iter().position(|number| *number == place)));
        let columns = columns.collect::<std::result::Result<Vec<_>, _>>().map_err(|_| unexpected())?;
        let (is_unique, is_primary, is_partial) = (row.is_true()?, row.is_true()?, row.is_true()?);
        let is_unique = is_unique && !is_partial && columns.iter().all(Option::is_some);
        Ok(Index { method, columns, is_unique, is_primary, is_partial })
    });
    Ok(Relation { indexes: indexes.collect::<Result<_>>()?, from: None, schema, name, kind, columns: found, pages, estimated_rows })
}

fn column(row: &mut Row, is_calculated: bool) -> Result<RemoteColumn> {
    let (name, is_never_null, can_read) = (row.text()?.to_string(), row.is_true()?, row.is_true()?);
    let text_order = match row.optional()? {
        Some("bytes") => Order::Bytes,
        Some("loose") => Order::Loose,
        _ => Order::Other,
    };
    let (number, modifier, kind, shown) = (row.number()?, row.number()?, row.text()?, row.text()?.to_string());
    let (of, of_kind, of_shown) = (row.optional_number()?, row.optional()?, row.optional()?);
    let values = of.map(|number| Box::new(RemoteType { number, modifier, is_enum: of_kind == Some("e"), values: None, name: of_shown.unwrap_or_default().into(), seen_scale: None }));
    let seen = row.optional()?.map(array).unwrap_or_default();
    let nulls = row.optional_number()?;
    let (different, most_common, width, order) = (row.optional_number()?, row.optional_number()?, row.optional_number()?, row.optional_number()?);
    let ends = row.optional()?.zip(row.optional()?).map(|(first, last)| [first.to_string(), last.to_string()]);
    let common = row.optional()?.map(array).unwrap_or_default();
    let is_open = number == 1700 && modifier < 0;
    let seen_scale = if is_open { seen.iter().chain(&common).map(|value| digits_after_point(value)).max().or(is_calculated.then_some(CALCULATED_SCALE)) } else { None };
    let ty = RemoteType { number, modifier, is_enum: kind == "e", values, name: shown, seen_scale };
    let estimates = nulls.map(|nulls| Estimates { nulls, different: different.unwrap_or(0.0), most_common: most_common.unwrap_or(0.0), width: width.unwrap_or(0.0), order, ends, common });
    Ok(RemoteColumn { name, ty, order: text_order, is_never_null, can_read, estimates })
}

/// How many there are without zeros at the end. The server may show some of them, but doesn't send them.
fn digits_after_point(number: &str) -> u8 {
    number.split_once('.').map_or(0, |(_, digits)| digits.trim_end_matches('0').len().min(u8::MAX as usize) as u8)
}

/// The values of an array of numbers or moments, such as `{1,"2024-01-01 00:00:00"}`. None of these has a quote or a comma in it.
fn array(text: &str) -> Vec<String> {
    let values = text.trim_start_matches('{').trim_end_matches('}').split(',').filter(|value| !value.is_empty());
    values.map(|value| value.trim_matches('"').to_string()).collect()
}

impl Connection {
    /// Everything about some tables. That's one round trip.
    pub async fn relations(&mut self, names: &[Name]) -> Result<Vec<Relation>> {
        let questions = Questions::new(names);
        let parameters = questions.parameters();
        self.send(&questions.queries(&parameters))?;
        // Thousands of columns with their statistics have a few MB.
        relations(names, &self.tables(256 << 20).await?)
    }
}
