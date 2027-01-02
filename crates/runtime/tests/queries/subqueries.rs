//! Subqueries of all kinds, compared with DuckDB. Random ones are nested up to five levels deep, in every place where an expression
//! can be.

use crate::{common::*, joins::{compare_real, tpch_query}, memory::table, once::{OnceFile, add_once}, orders::random_rule};
use runtime::{AddedFilters, Engine, Error, Filtering, GroupOptions, GroupingTables, GroupsFirst, JoinOptions, JoinRule, Linking, MemoryColumn, MemoryTable, Optimization, OptimizerOptions, Options, ResultOptions, RoundOptions, SortOptions, SpillOptions, Strategy, SubqueryFilters, Type};
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    process::Command,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

// ---- Random queries ----

/// All tables have the same columns, but different rows.
pub const TABLES: [&str; 5] = ["a", "b", "c", "d", "e"];

/// Tables with few different values, so that subqueries often have a match, no match, or several ones. One of them is empty now and
/// then.
pub fn random_tables(random: &mut Random) -> Vec<Vec<TestColumn>> {
    let has_empty = random.below(3) == 0;
    let empty = random.below(TABLES.len());
    let mut table = |number: usize| {
        let rows = if has_empty && number == empty { 0 } else { *random.pick(&[1, 5, 20, 60, 200]) };
        let texts: Vec<String> = ["", "x", "one", "two", "a longer text with 1", "a longer text with 2", "a longer text with 3"].map(String::from).to_vec();
        let nulls = random.pick(&[0, 5, 20]);
        let mut column = |name: &str, ty: Type, least: i64, most: i64| {
            let nullable = *nulls > 0;
            let value = |_| (!nullable || random.below(100) >= *nulls).then(|| least + random.below((most - least + 1) as usize) as i64);
            TestColumn { name: name.into(), ty, values: (0..rows).map(value).collect(), texts: if ty == Type::Text { texts.clone() } else { vec![] }, nullable }
        };
        let mut columns = vec![
            column("k", Type::Int32, 0, 8),
            column("m", Type::Int64, 0, 5),
            column("x", Type::Int32, -10, 30),
            column("y", Type::Int64, -100, 100),
            column("money", Type::Decimal { digits: 9, scale: 2 }, -500, 3000),
            column("s", Type::Text, 0, 6),
            column("day", Type::Date, 9000, 9010),
        ];
        columns.push(TestColumn::new("id", Type::Int32, (0..rows as i64).map(Some).collect(), false));
        columns
    };
    (0..TABLES.len()).map(&mut table).collect()
}

/// The same tables in DuckDB. Without what it finds out from statistics, because then it can take a `LIMIT` for one that makes no difference.
fn setup(tables: &[Vec<TestColumn>], directory: &Directory) -> String {
    let tables = TABLES.iter().zip(tables).map(|(name, columns)| create_named_table(name, columns, &directory.0));
    ["SET disabled_optimizers = 'statistics_propagation';\nSET order_by_non_integer_literal = true;\n".to_string()].into_iter().chain(tables).collect()
}

/// What a value is, as far as the queries care.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Number,
    Money,
    Text,
    Day,
    /// Of numbers. Only for `unnest` and `len`.
    List,
}

const COLUMNS: [(&str, Kind); 8] =
    [("k", Kind::Number), ("m", Kind::Number), ("x", Kind::Number), ("y", Kind::Number), ("money", Kind::Money), ("s", Kind::Text), ("day", Kind::Day), ("id", Kind::Number)];

/// Something that an expression can use: a column, or the key or aggregate of a group.
type Named = (String, Kind);

/// How a subquery may refer to the queries around it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Correlated {
    Never,
    /// Any of them, in any way.
    Always,
}

struct Generator<'r> {
    random: &'r mut Random,
    correlated: Correlated,
    /// Whether tables have a column with lists, and subqueries go through these and the words of texts.
    has_lists: bool,
    /// So that all tables have different names.
    aliases: usize,
    /// The names from `WITH` that can be used right now, with the kinds of their columns.
    named: Vec<(String, Vec<Kind>)>,
}

/// What an expression can use: its own query first, and then those around it.
type Scopes<'s> = &'s [Vec<Named>];

/// The same for a query with these names within others. If a value of an outer row fails, the error says so.
fn within(own: Vec<Named>, around: Scopes) -> Vec<Vec<Named>> {
    let outside = |scope: &Vec<Named>| scope.iter().map(|(name, kind)| (name.replace("'no'", "'outside'"), *kind)).collect();
    [own].into_iter().chain(around.iter().map(outside)).collect()
}

impl Generator<'_> {
    fn below(&mut self, n: usize) -> usize {
        self.random.below(n)
    }

    fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        self.random.pick(from)
    }

    fn alias(&mut self) -> String {
        self.aliases += 1;
        format!("t{}", self.aliases)
    }

    /// A column of this kind, from the query itself or one around it.
    fn column(&mut self, kind: Kind, scopes: Scopes) -> Option<String> {
        let of = |scope: &Vec<Named>| scope.iter().filter(|(_, other)| *other == kind).map(|(name, _)| name.clone()).collect::<Vec<_>>();
        if scopes.len() > 1 && self.correlated != Correlated::Never && self.below(4) == 0 {
            let outer = 1 + self.below(scopes.len() - 1);
            let names = of(&scopes[outer]);
            if !names.is_empty() {
                return Some(self.random.pick(&names).clone());
            }
        }
        let own = scopes.first().map(of).unwrap_or_default();
        (!own.is_empty()).then(|| self.random.pick(&own).clone())
    }

    fn constant(&mut self, kind: Kind) -> String {
        match kind {
            Kind::Number => (self.below(40) as i64 - 10).to_string(),
            Kind::Money => format!("{}.{:02}", self.below(30), self.below(100)),
            Kind::Text => format!("'{}'", self.pick(&["", "x", "two", "a longer text with 2", "zzz"])),
            Kind::Day => format!("DATE '1994-08-{:02}'", 20 + self.below(12)),
            Kind::List => format!("[{}, 3, {}]", self.below(5), self.below(5)),
        }
    }

    /// A column or a constant. With other values in too many places, some queries would never end.
    fn simple(&mut self, kind: Kind, scopes: Scopes) -> String {
        self.column(kind, scopes).unwrap_or_else(|| self.constant(kind))
    }

    /// A number for a condition between two tables or two queries. In half of them, it's also there for null. Rules that only think of plain columns get that wrong.
    fn side(&mut self, name: &str) -> String {
        let constant = self.below(6);
        match self.below(8) {
            0 | 1 => format!("coalesce({name}, {constant})"),
            2 => format!("CASE WHEN {name} IS NULL THEN {constant} ELSE {name} END"),
            3 => format!("concat({name}, '{constant}')::BIGINT"),
            _ => name.into(),
        }
    }

    /// Whether two numbers are the same, in a query and in the one around it.
    fn same(&mut self, own: &str, outer: &str) -> String {
        let (own, outer) = (self.side(own), self.side(outer));
        match self.below(16) {
            0 | 1 => format!("{own} IS NOT DISTINCT FROM {outer}"),
            2 => format!("coalesce({own} = {outer}, {})", self.pick(&["true", "false"])),
            _ => format!("{own} = {outer}"),
        }
    }

    /// A value that's looked up. For many of them, null is something else.
    fn looked_up(&mut self, kind: Kind, scopes: Scopes, depth: usize) -> String {
        let value = self.value(kind, scopes, depth);
        if self.below(3) == 0 { format!("coalesce({value}, {})", self.constant(kind)) } else { value }
    }

    fn value(&mut self, kind: Kind, scopes: Scopes, depth: usize) -> String {
        if depth > 0 && self.below(4) == 0 {
            return self.scalar(kind, scopes, depth - 1);
        }
        if self.has_lists && kind == Kind::Number && self.below(8) == 0 {
            return format!("len({})", self.simple(Kind::List, scopes));
        }
        let column = self.column(kind, scopes);
        match self.below(11) {
            0 => self.constant(kind),
            1 if kind == Kind::Number => format!("({} + {})", self.value(kind, scopes, depth), self.value(kind, scopes, 0)),
            2 if kind == Kind::Number => format!("length({})", self.value(Kind::Text, scopes, depth)),
            3 => format!("CASE WHEN {} THEN {} ELSE {} END", self.condition(scopes, depth), self.value(kind, scopes, depth / 2), self.value(kind, scopes, 0)),
            4 => format!("coalesce({}, {})", self.value(kind, scopes, depth), self.constant(kind)),
            5 => {
                let (a, b) = (self.value(kind, scopes, depth), self.simple(kind, scopes));
                of_nullable(&a, &b, kind == Kind::Text, self.random)
            }
            _ => column.unwrap_or_else(|| self.constant(kind)),
        }
    }

    fn kind(&mut self) -> Kind {
        *self.random.pick(&[Kind::Number, Kind::Number, Kind::Number, Kind::Money, Kind::Text, Kind::Day])
    }

    fn condition(&mut self, scopes: Scopes, depth: usize) -> String {
        if depth > 0 && self.below(3) == 0 {
            return self.subquery_condition(scopes, depth - 1);
        }
        let kind = self.kind();
        match self.below(13) {
            0 => format!("({} AND {})", self.condition(scopes, depth), self.condition(scopes, depth / 2)),
            1 | 2 => format!("({} OR {})", self.condition(scopes, depth), self.condition(scopes, depth / 2)),
            3 => format!("NOT ({})", self.condition(scopes, depth)),
            4 => format!("{} IS {}NULL", self.value(kind, scopes, depth), self.pick(&["", "NOT "])),
            5 => format!("{} IN ({}, {})", self.value(kind, scopes, depth), self.constant(kind), self.constant(kind)),
            6 => {
                let (a, b) = (self.value(kind, scopes, depth), self.simple(kind, scopes));
                is_nullable(&a, &b, self.random)
            }
            _ => {
                let op = self.pick(&["=", "<>", "<", "<=", ">", ">=", "IS DISTINCT FROM", "IS NOT DISTINCT FROM"]);
                let other = if kind == Kind::Number && self.below(6) == 0 { Kind::Money } else { kind };
                format!("{} {op} {}", self.value(kind, scopes, depth), self.value(other, scopes, depth))
            }
        }
    }

    fn subquery_condition(&mut self, scopes: Scopes, depth: usize) -> String {
        let not = self.pick(&["", "NOT "]);
        if self.below(6) == 0 {
            let kind = self.kind();
            let set = self.set(&[kind], scopes, depth);
            return if self.below(3) == 0 { format!("{not}EXISTS ({set})") } else { format!("{} {not}IN ({set})", self.looked_up(kind, scopes, 0)) };
        }
        if self.below(2) == 0 {
            let list = self.random.pick(&["*", "1", "5 + 5"]);
            let from = self.from(scopes, depth);
            return format!("{not}EXISTS (SELECT {list} FROM {}{})", from.sql, self.filter(&from, scopes, depth));
        }
        let kind = self.kind();
        let value = self.looked_up(kind, scopes, depth / 2);
        let from = self.from(scopes, depth);
        let filter = self.filter(&from, scopes, depth);
        let inner = within(from.names.clone(), scopes);
        if self.below(6) == 0 {
            // The groups that a key has.
            let key = from.names[0].0.clone();
            return format!("{} {not}IN (SELECT {key} FROM {}{filter} GROUP BY {key} HAVING count(*) > {})", self.looked_up(Kind::Number, scopes, 0), from.sql, self.below(4));
        }
        let column = self.looked_up(kind, &inner, depth / 2);
        let subquery = format!("(SELECT {}{column} FROM {}{filter})", self.pick(&["", "", "DISTINCT "]), from.sql);
        match self.below(6) {
            0 => format!("{value} {} {} {subquery}", self.pick(&["=", "<>", "<", ">="]), self.pick(&["ANY", "ALL"])),
            1 => {
                let other = self.kind();
                format!("({value}, {}) {not}IN (SELECT {column}, {} FROM {}{filter})", self.value(other, scopes, 0), self.value(other, &inner, 0), from.sql)
            }
            _ => format!("{value} {not}IN {subquery}"),
        }
    }

    /// A subquery with at most one row, apart from a few where nothing makes sure of that.
    fn scalar(&mut self, kind: Kind, scopes: Scopes, depth: usize) -> String {
        if self.correlated == Correlated::Always && !scopes.is_empty() && self.below(10) == 0 {
            // Without a table.
            let scopes = within(vec![], scopes);
            let scopes = &scopes[1..];
            let filter = if self.below(2) == 0 { format!(" WHERE {}", self.condition(scopes, depth / 2)) } else { String::new() };
            return format!("(SELECT {}{filter})", self.value(kind, scopes, depth / 2));
        }
        if self.below(8) == 0 {
            let alias = self.alias();
            return format!("(SELECT {}({alias}.c0) FROM ({}) AS {alias} (c0))", self.pick(&["min", "max"]), self.set(&[kind], scopes, depth));
        }
        if self.below(12) == 0 {
            // The number of a value from a list with all of them.
            let (set, place) = (self.set(&[kind], scopes, depth), 1 + self.below(3));
            let alias = self.alias();
            return format!("(ARRAY(SELECT {alias}.c0 FROM ({set}) AS {alias} (c0) ORDER BY 1))[{place}]");
        }
        let from = self.from(scopes, depth);
        let filter = self.filter(&from, scopes, depth);
        let inner = within(from.names.clone(), scopes);
        if self.below(40) == 0 {
            return format!("(SELECT {} FROM {}{filter})", self.value(kind, &inner, depth), from.sql);
        }
        if self.below(5) == 0 {
            // The order leaves no doubt which row is the first one.
            let value = self.value(kind, &inner, depth);
            let keys = from.names.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>().join(", ");
            let (direction, offset) = (self.pick(&["", " DESC"]), self.pick(&["", "", " OFFSET 2"]));
            return format!("(SELECT {value} FROM {}{filter} ORDER BY 1{direction}, {keys} LIMIT 1{offset})", from.sql);
        }
        let aggregate = match kind {
            Kind::Number => self.pick(&["sum", "min", "max", "count", "count DISTINCT"]),
            Kind::Text => self.pick(&["min", "max", "string_agg", "string_agg DISTINCT"]),
            _ => self.pick(&["min", "max"]),
        };
        let argument = self.value(kind, &inner, depth);
        let aggregate = match aggregate {
            "count DISTINCT" => format!("count(DISTINCT {argument})"),
            // A subquery in there would be another one in the order.
            "string_agg" if !argument.contains("SELECT") => format!("string_agg({argument}, ',' ORDER BY {argument})"),
            "string_agg DISTINCT" if !argument.contains("SELECT") => format!("string_agg(DISTINCT {argument}, ' and ' ORDER BY {argument} DESC)"),
            "string_agg" | "string_agg DISTINCT" => format!("max({argument})"),
            "count" if self.below(2) == 0 => "count(*)".into(),
            name => format!("{name}({argument})"),
        };
        let having = if self.below(5) == 0 { format!(" HAVING count(*) > {}", self.below(4)) } else { String::new() };
        let around = match self.below(4) {
            0 if kind == Kind::Number => format!("{aggregate} + {}", self.below(5)),
            1 => format!("coalesce({aggregate}, {})", self.constant(kind)),
            _ => aggregate,
        };
        format!("(SELECT {around} FROM {}{filter}{having})", from.sql)
    }

    /// A table, a subquery, or several of them that are joined.
    fn from(&mut self, scopes: Scopes, depth: usize) -> From {
        let mut first = if self.has_lists && !scopes.is_empty() && self.below(2) == 0 { self.values_of_list(scopes) } else { self.table(depth) };
        for _ in 0..2 {
            if self.below(3) == 0 {
                first = self.join(first, scopes, depth);
            }
        }
        if self.correlated == Correlated::Always && depth > 0 && self.below(6) == 0 {
            let alias = self.alias();
            let (sql, kinds) = self.rows(&[&[first.names.clone()], scopes].concat(), depth - 1);
            let list = (0..kinds.len()).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
            let (join, on) = self.random.pick(&[(",", ""), (", LATERAL", ""), ("JOIN LATERAL", " ON true"), ("LEFT JOIN LATERAL", " ON true")]);
            first.sql = format!("{} {join} ({sql}) AS {alias} ({list}){on}", first.sql);
            first.names.extend(kinds.iter().enumerate().map(|(i, kind)| (format!("{alias}.c{i}"), *kind)));
        }
        first
    }

    /// The same tables, joined with another one.
    fn join(&mut self, first: From, scopes: Scopes, depth: usize) -> From {
        let other = self.table(depth / 2);
        // In a key, a value that fails is always an error, also if nothing would match it.
        let in_key = |from: &From| from.names.iter().map(|(name, kind)| (name.replace("'no'", "'a key'"), *kind)).collect::<Vec<Named>>();
        let numbers = |names: &[Named]| names.iter().filter(|(_, kind)| *kind == Kind::Number).map(|(name, _)| name.clone()).collect::<Vec<_>>();
        let both = [in_key(&first), in_key(&other)];
        let (left, right) = (numbers(&both[0]), numbers(&both[1]));
        // There's always a number. The first one often has the same values in both.
        let mut on = format!("{} = {}", self.side(&left[0]), self.side(&right[0]));
        let id = other.names.iter().map(|(name, _)| name).find(|name| name.ends_with(".id"));
        // Only a number that's there once leaves no doubt which match is the best one.
        if let Some(id) = id && self.below(12) == 0 {
            let (kind, value, op) = (self.pick(&["", "LEFT "]), self.random.pick(&left).clone(), self.pick(&["<", "<=", ">", ">="]));
            let (mark, direction) = (self.alias(), if op.starts_with('>') { "DESC" } else { "" });
            let sql = format!("{} /*{mark} asof {id} {direction}*/ ASOF {kind}JOIN {} /*{mark}*/ ON {on} AND {value} {op} {id} /*{mark}*/", first.sql, other.sql);
            return From { sql, names: [first.names, other.names].concat(), guards: [first.guards, other.guards].concat() };
        }
        let (own, others) = (self.random.pick(&left).clone(), self.random.pick(&right).clone());
        let (own, others) = (self.side(&own), self.side(&others));
        match self.below(12) {
            0 | 1 => on = format!("{own} = {others}"),
            2 => on += &format!(" AND {own} = {others}"),
            3 | 4 => on += &format!(" AND {own} {} {others}", self.pick(&["<", "<=", ">", ">=", "<>"])),
            // Without a key, but not with too many pairs.
            5 if let Some(id) = id => on = format!("{own} {} {others} AND {id} < 7", self.pick(&["<", ">", "<>"])),
            _ => {}
        }
        // An unnested list is about the queries around this one, which isn't possible on every side.
        let kind = if first.sql.contains("unnest") { self.pick(&["JOIN", "LEFT JOIN"]) } else {
            self.pick(&["JOIN", "JOIN", "JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "SEMI JOIN", "ANTI JOIN"])
        };
        // Only a subquery connects them.
        if kind == "JOIN" && self.below(8) == 0 {
            on = self.linked(&left, &right);
        }
        if self.below(5) == 0 {
            // If something from outside or a subquery is in the condition of an outer join, DuckDB can't run it, or gets it wrong. See docs/other_engine_bugs.md.
            let side = self.below(2);
            let condition = if kind == "JOIN" { self.condition(&within(both.concat(), scopes), depth / 2) } else { self.condition(&both[side..][..1], 0) };
            on += &format!(" AND {condition}");
        }
        let has_both = !["SEMI JOIN", "ANTI JOIN"].contains(&kind);
        let (names, guards) = if has_both { ([first.names, other.names].concat(), [first.guards, other.guards].concat()) } else { (first.names, first.guards) };
        let sql = if has_both { format!("{} {kind} {} ON {on}", first.sql, other.sql) } else {
            let mark = self.alias();
            format!("{} /*{mark} {}*/ {kind} {} /*{mark}*/ ON {on} /*{mark}*/", first.sql, kind.to_lowercase(), other.sql)
        };
        From { sql, names, guards }
    }

    /// A condition that a pair of rows passes if another table has both of these numbers in one row.
    fn linked(&mut self, left: &[String], right: &[String]) -> String {
        let (alias, table) = (self.alias(), self.pick(&TABLES));
        let mut own = || format!("{alias}.{}", self.random.pick(&["k", "m", "id", "x"]));
        let [first, second, third] = [own(), own(), own()];
        let (left, right) = (self.random.pick(left).clone(), self.random.pick(right).clone());
        let connects = self.same(&first, &left);
        let more = if self.below(3) == 0 { format!(" AND {third} {} {right}", self.pick(&["<", ">=", "<>"])) } else { String::new() };
        if self.below(2) == 0 {
            format!("{} IN (SELECT {second} FROM {table} AS {alias} WHERE {connects}{more})", self.side(&right))
        } else {
            format!("EXISTS (SELECT 1 FROM {table} AS {alias} WHERE {connects} AND {}{more})", self.same(&second, &right))
        }
    }

    /// The values of a list from a query around this one, or the words of a text.
    fn values_of_list(&mut self, scopes: Scopes) -> From {
        let alias = self.alias();
        let around = 1.min(scopes.len() - 1) * (self.below(4) == 0) as usize;
        let list = self.simple(Kind::List, &scopes[around..]);
        let (sql, first) = match self.below(3) {
            0 => return From { sql: format!("unnest({list}) AS {alias} (c0)"), names: vec![(format!("{alias}.c0"), Kind::Number)], guards: vec![] },
            1 => (format!("unnest({list}) WITH ORDINALITY AS {alias} (c0, c1)"), Kind::Number),
            _ => (format!("unnest(string_to_array({} || ' w', ' ')) WITH ORDINALITY AS {alias} (c0, c1)", self.simple(Kind::Text, &scopes[around..])), Kind::Text),
        };
        // The first one has to be a number.
        From { sql, names: vec![(format!("{alias}.c1"), Kind::Number), (format!("{alias}.c0"), first)], guards: vec![] }
    }

    /// A table with one more column. Many of its rows have the same list.
    fn table_with_lists(&mut self) -> From {
        let (alias, table) = (self.alias(), self.pick(&TABLES));
        let names = |names: &[(&str, Kind)]| names.iter().map(|(name, kind)| (format!("{alias}.{name}"), *kind)).chain([(format!("{alias}.l"), Kind::List)]).collect();
        if self.below(3) == 0 {
            let sql = format!("(SELECT k, m, array_agg(x ORDER BY id) AS l FROM {table} GROUP BY k, m) AS {alias}");
            return From { sql, names: names(&[("k", Kind::Number), ("m", Kind::Number)]), guards: vec![] };
        }
        // Without any values if `m` is large, and null if that's null.
        let list = self.pick(&["[k, x, 3][m:]", "[k % 3, NULL, 2, 2][m:]", "[id, x][m:]", "[k % 2, 5]"]);
        From { sql: format!("(SELECT *, {list} AS l FROM {table}) AS {alias}"), names: names(&COLUMNS), guards: vec![] }
    }

    fn table(&mut self, depth: usize) -> From {
        if self.has_lists && self.below(3) > 0 {
            return self.table_with_lists();
        }
        let alias = self.alias();
        if depth == 0 || self.below(3) > 0 {
            let table = self.pick(&TABLES);
            let mut from = From { sql: format!("{table} AS {alias}"), names: COLUMNS.iter().map(|(name, kind)| (format!("{alias}.{name}"), *kind)).collect(), guards: vec![] };
            if self.below(10) == 0 {
                // The same numbers, but it fails for some. Mostly, a filter rules these rows out.
                let (x, limit) = (format!("{alias}.x"), 20 + self.below(8));
                let name = from.names.iter_mut().find(|(name, _)| *name == x).expect("all tables have it");
                name.0 = format!("CAST(CASE WHEN {x} > {limit} THEN 'no' ELSE {x}::VARCHAR END AS INTEGER)");
                from.guards.push(format!("{x} <= {limit}"));
            }
            return from;
        }
        let (sql, kinds) = match self.below(8) {
            0 => self.constants(),
            // Mostly the same name again, so that several places read it.
            1..5 if !self.named.is_empty() => {
                let number = self.below(self.named.len());
                let (name, kinds) = self.named[number].clone();
                (format!("SELECT * FROM {name}"), kinds)
            }
            _ => self.rows(&[], depth - 1),
        };
        // The first one has to be a number, to join with.
        let names = kinds.iter().enumerate().map(|(i, kind)| (format!("{alias}.c{i}"), *kind)).collect();
        let list = (0..kinds.len()).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
        From { sql: format!("({sql}) AS {alias} ({list})"), names, guards: vec![] }
    }

    fn filter(&mut self, from: &From, scopes: Scopes, depth: usize) -> String {
        let inner = within(from.names.clone(), scopes);
        let mut conditions = if self.below(4) > 0 { from.guards.clone() } else { vec![] };
        // Most subqueries have the same key as the query around them.
        if let Some(outer) = inner.get(1)
            && self.correlated != Correlated::Never
            && self.below(4) > 0
        {
            let key = |of: &[Named], random: &mut Random| of.iter().filter(|(_, kind)| *kind == Kind::Number).map(|(name, _)| name.clone()).take(1 + random.below(2)).last();
            if let (Some(own), Some(outer)) = (key(&from.names, self.random), key(outer, self.random)) {
                conditions.push(self.same(&own, &outer));
            }
            // Now and then, it connects two tables of the query around it.
            if self.below(4) == 0 {
                let numbers = |of: &[Named]| of.iter().filter(|(_, kind)| *kind == Kind::Number).map(|(name, _)| name.clone()).collect::<Vec<_>>();
                let (own, outer) = (numbers(&from.names), numbers(outer));
                if !own.is_empty() && !outer.is_empty() {
                    let (own, outer) = (self.random.pick(&own).clone(), self.random.pick(&outer).clone());
                    conditions.push(self.same(&own, &outer));
                }
            }
        }
        if self.below(3) > 0 {
            conditions.push(self.condition(&inner, depth));
        }
        if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) }
    }

    /// A query with any number of rows, and the kinds of its columns. The first one is always a number.
    fn rows(&mut self, scopes: Scopes, depth: usize) -> (String, Vec<Kind>) {
        let mut kinds = vec![Kind::Number];
        kinds.extend((0..self.below(3)).map(|_| self.kind()));
        (self.rows_of(&kinds, scopes, depth), kinds)
    }

    /// `VALUES` with a few rows, some of which have nulls.
    fn constants(&mut self) -> (String, Vec<Kind>) {
        let mut kinds = vec![Kind::Number];
        kinds.extend((0..self.below(3)).map(|_| self.kind()));
        let rows: Vec<String> = (0..1 + self.below(4)).map(|row| {
            // Only the first row says for sure what type a column has.
            let values = kinds.iter().map(|kind| if row > 0 && self.below(5) == 0 { "NULL".into() } else { self.constant(*kind) }).collect::<Vec<_>>();
            format!("({})", values.join(", "))
        }).collect();
        (format!("VALUES {}", rows.join(", ")), kinds)
    }

    /// One whose columns are of these kinds.
    fn rows_of(&mut self, kinds: &[Kind], scopes: Scopes, depth: usize) -> String {
        if depth > 0 && self.below(8) == 0 {
            let (rows, own) = self.rows(scopes, depth - 1);
            let name = format!("w{}", self.alias());
            let list = (0..own.len()).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
            self.named.push((name.clone(), own));
            let sql = self.rows_of(kinds, scopes, depth - 1);
            self.named.pop();
            // A second `WITH` would need brackets.
            return if sql.starts_with("WITH ") { format!("WITH {name} ({list}) AS ({rows}) SELECT * FROM ({sql}) AS {name}_") } else { format!("WITH {name} ({list}) AS ({rows}) {sql}") };
        }
        let mut sql = if self.below(6) == 0 { self.set(kinds, scopes, depth) } else { self.select(kinds, scopes, depth) };
        if self.below(4) == 0 {
            let keys = (1..=kinds.len()).map(|i| format!("{i}{}", self.pick(&["", " DESC", " NULLS FIRST"]))).collect::<Vec<_>>().join(", ");
            sql += &format!(" ORDER BY {keys}{}{}", self.pick(&["", " LIMIT 1", " LIMIT 7"]), self.pick(&["", "", " OFFSET 1"]));
        }
        sql
    }

    /// `UNION`, `INTERSECT` and `EXCEPT`.
    fn set(&mut self, kinds: &[Kind], scopes: Scopes, depth: usize) -> String {
        let side = |generator: &mut Self| if generator.below(4) == 0 { format!("({})", generator.rows_of(kinds, scopes, depth / 2)) } else { generator.select(kinds, scopes, depth / 2) };
        let mut sql = side(self);
        for _ in 0..1 + self.below(2) {
            let op = self.pick(&["UNION ALL", "UNION ALL", "UNION", "INTERSECT", "EXCEPT", "INTERSECT ALL", "EXCEPT ALL"]);
            sql = format!("{sql} {op} {}", side(self));
        }
        sql
    }

    fn select(&mut self, kinds: &[Kind], scopes: Scopes, depth: usize) -> String {
        let from = self.from(scopes, depth);
        let filter = self.filter(&from, scopes, depth);
        let inner = within(from.names.clone(), scopes);
        let (list, rest) = match self.below(4) {
            0 => {
                let mut keys: Vec<Named> = kinds.iter().take(1 + self.below(2)).map(|kind| (self.value(*kind, &inner, depth / 2), *kind)).collect();
                // Constants could mean something else.
                keys.iter_mut().filter(|(key, _)| !key.contains('.') || key.starts_with(|char: char| char.is_ascii_digit())).for_each(|key| *key = from.names[0].clone());
                let numbers: Vec<String> = from.names.iter().filter(|(_, kind)| *kind == Kind::Number).map(|(name, _)| name.clone()).collect();
                let mut of_groups: Vec<Named> = keys.clone();
                for _ in 0..1 + self.below(2) {
                    of_groups.push((format!("{}({})", self.pick(&["sum", "min", "max", "count"]), self.random.pick(&numbers)), Kind::Number));
                }
                let keys: Vec<String> = keys.into_iter().map(|(key, _)| key).collect();
                let group_by = match self.below(3) {
                    0 => {
                        let sets = self.pick(&["ROLLUP ({0}{1})", "CUBE ({0}{1})", "{0}, ROLLUP ({0}{1})", "GROUPING SETS (({0}{1}), {0})"]);
                        // If it's only about the query around this one, it belongs there.
                        if from.names.iter().any(|(name, _)| *name == keys[0]) {
                            of_groups.push((format!("grouping({})", keys[0]), Kind::Number));
                        }
                        // DuckDB can tell two of the same key apart.
                        let second = keys.get(1).filter(|key| **key != keys[0]).map_or(String::new(), |key| format!(", {key}"));
                        sets.replace("{0}", &keys[0]).replace("{1}", &second)
                    }
                    _ => keys.join(", "),
                };
                let groups = within(of_groups, scopes);
                let list: Vec<String> = kinds.iter().map(|kind| self.of_groups(*kind, &groups, depth)).collect();
                let having = if self.below(3) == 0 { format!(" HAVING {}", self.condition_of_groups(&groups, depth)) } else { String::new() };
                (list, format!(" GROUP BY {group_by}{having}"))
            }
            1 if self.below(2) == 0 => {
                // The order leaves no doubt which row comes first, as far as anybody can tell.
                let all = from.names.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>().join(", ");
                let (number, key) = (self.value(Kind::Number, &inner, 0), self.random.pick(&from.names).0.clone());
                let function = self.pick(&["row_number()", "count(*)", "sum({})", "min({})", "max({})", "rank()", "lag({})", "first_value({})", "dense_rank()"]).replace("{}", &number);
                let partition = if self.below(3) > 0 { format!("PARTITION BY {key} ") } else { String::new() };
                let window = format!("{function} OVER ({partition}ORDER BY {}{all})", self.pick(&["", &format!("{number}, "), &format!("{number} DESC, ")]));
                let mut list: Vec<String> = kinds.iter().map(|kind| self.value(*kind, &inner, depth / 2)).collect();
                if let Some(at) = kinds.iter().rposition(|kind| *kind == Kind::Number) {
                    list[at] = window;
                }
                (list, String::new())
            }
            _ => (kinds.iter().map(|kind| self.value(*kind, &inner, depth)).collect(), String::new()),
        };
        let distinct = self.pick(&["", "", "DISTINCT "]);
        format!("SELECT {distinct}{} FROM {}{filter}{rest}", list.join(", "), from.sql)
    }

    /// What subqueries can use of groups: keys that are columns, and aggregates.
    fn names_of_groups(groups: Scopes) -> Vec<Vec<Named>> {
        let is_name = |name: &str| ["sum(", "min(", "max(", "count(", "grouping("].iter().any(|start| name.starts_with(start)) || name.chars().all(|char| char.is_ascii_alphanumeric() || char == '.');
        let keys = groups[0].iter().filter(|(name, _)| is_name(name)).cloned().collect();
        [&[keys], &groups[1..]].concat()
    }

    /// Something about groups: only their keys and aggregates, and never a part of one.
    fn of_groups(&mut self, kind: Kind, groups: Scopes, depth: usize) -> String {
        if depth > 0 && self.below(4) == 0 {
            return self.scalar(kind, &Self::names_of_groups(groups), depth - 1);
        }
        if kind == Kind::Text && self.below(2) == 0 {
            // A text that's a part of the query, and only chosen once the group is complete.
            let (number, limit) = (self.of_groups(Kind::Number, groups, 0), self.constant(Kind::Number));
            return match self.below(3) {
                0 => format!("CASE WHEN {number} > {limit} THEN 'a longer text with 2' ELSE 'this one is for all others' END"),
                1 => format!("substring('some words that are a part of the query', (1 + abs({number}) % 9)::BIGINT)"),
                _ => format!("coalesce({}, 'instead of nothing, a longer text')", self.column(kind, groups).unwrap_or_else(|| format!("CASE WHEN {number} > {limit} THEN 'a longer text with 1' END"))),
            };
        }
        self.column(kind, groups).unwrap_or_else(|| self.constant(kind))
    }

    fn condition_of_groups(&mut self, groups: Scopes, depth: usize) -> String {
        if depth > 0 && self.below(4) == 0 {
            return self.subquery_condition(&Self::names_of_groups(groups), depth - 1);
        }
        format!("{} {} {}", self.of_groups(Kind::Number, groups, depth), self.pick(&["<", ">=", "<>"]), self.of_groups(Kind::Number, groups, depth))
    }

    /// A whole query, sometimes with names from `WITH`.
    fn statement(&mut self, depth: usize) -> String {
        if self.below(5) > 0 {
            return self.rows(&[], depth).0;
        }
        // Often with a text, which can have its bytes somewhere else. Somebody has to read these as well, and not only count rows.
        let mut kinds = vec![Kind::Number];
        kinds.extend((0..self.below(3)).map(|_| self.kind()));
        kinds.extend((self.below(3) > 0).then_some(Kind::Text));
        let mut named = self.rows_of(&kinds, &[], depth);
        let mut list = (0..kinds.len()).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
        if self.below(3) == 0 {
            // An alias in its own conditions, which the query around it has as a column.
            let names = |name: &dyn Fn(usize) -> String| (0..kinds.len()).map(name).collect::<Vec<_>>().join(", ");
            let condition = self.pick(&["WHERE c0 <> 3", "WHERE c0 IS NULL OR c0 < 20", "QUALIFY row_number() OVER (ORDER BY c0) > 0 AND c0 <> 3"]);
            named = format!("SELECT {} FROM ({named}) AS n ({}) {condition}", names(&|i| format!("n{i} AS c{i}")), names(&|i| format!("n{i}")));
        }
        if self.below(4) == 0 {
            // Values of other types, which are only calculated at the end.
            let value = self.pick(&["[c0, NULL, c0 + 1]", "['some text of a list', c0::VARCHAR]", "(c0 % 1000)::DECIMAL(38, 4) * 1234567890123456789", "INTERVAL 1 DAY * (c0 % 1000)::INTEGER", "{'a': c0, 'b': 'some text of a struct'}"]);
            named = format!("SELECT *, {value} FROM ({named}) AS n ({list})");
            list += ", more";
        }
        let around = match self.below(7) {
            0 => format!("SELECT * FROM q WHERE c0 >= (SELECT {}(c0) FROM q)", self.pick(&["min", "avg", "max"])),
            4 => "SELECT * FROM q WHERE (SELECT count(*) FROM q) > 1".into(),
            5 => "SELECT r.* FROM q JOIN q AS r ON q.c0 = r.c0 WHERE q.c0 > (SELECT min(c0) FROM q)".into(),
            6 => format!("SELECT c0, count(*), max(c{}) FROM q WHERE c0 IN (SELECT max(c0) FROM q UNION ALL SELECT c0 FROM q) GROUP BY c0", kinds.len() - 1),
            1 => "SELECT q.c0, count(*) FROM q JOIN q AS r ON q.c0 = r.c0 GROUP BY q.c0".into(),
            2 => "WITH r AS (SELECT c0, count(*) AS n FROM q GROUP BY c0) SELECT * FROM r WHERE n = (SELECT max(n) FROM r)".into(),
            _ => "SELECT count(*), sum(c0) FROM q WHERE EXISTS (SELECT * FROM q WHERE c0 > 3)".into(),
        };
        format!("WITH q ({list}) AS ({named}) {around}")
    }
}

/// Something in `FROM`.
struct From {
    sql: String,
    names: Vec<Named>,
    /// Conditions that rule out the rows for which one of the names fails.
    guards: Vec<String>,
}

/// Engines that run subqueries in different ways, all with the same tables.
struct Ways {
    engines: Vec<(String, Engine)>,
    /// The tables of the last one, which can only be read once.
    files: Vec<Arc<OnceFile>>,
}

/// With and without a filter from the query around them, and for all keys or just for the values that the outer rows have. They also read tables in
/// different orders, and go without some optimizations.
fn all_ways(seed: u64, tables: &[Vec<TestColumn>]) -> Ways {
    let default = OptimizerOptions::default();
    let usual = JoinOptions::default().rule;
    // With many tables, it takes too long to find any order that's possible.
    let random = |seed: u64| {
        let (usual, random) = (usual.clone(), random_rule(seed));
        let rule: JoinRule = Arc::new(move |joins, finished, estimates| if joins.tables.len() > 12 { usual(joins, finished, estimates) } else { random(joins, finished, estimates) });
        JoinOptions { rule, ..Default::default() }
    };
    let one = Optimization::ALL[seed as usize % Optimization::ALL.len()];
    let without = |without: &[Optimization]| OptimizerOptions { without: without.iter().copied().collect(), ..default.clone() };
    let options = [
        ("usual".to_string(), default.clone(), JoinOptions::default()),
        ("filters never".into(), OptimizerOptions { filters: SubqueryFilters::Never, first_rounds: Some(1), ..default.clone() }, JoinOptions::default()),
        ("filters always".into(), OptimizerOptions { filters: SubqueryFilters::Always, between: Linking::Always, grouping: GroupingTables::Always(seed), most_grouped: Some(1 + seed as usize % 4), first_rounds: Some(2), ..default.clone() }, JoinOptions { added_filters: if seed % 2 == 0 { AddedFilters::NeverKept } else { AddedFilters::AlwaysKept }, ..random(seed) }),
        // This also joins what would be functions of lists.
        ("only outer values".into(), OptimizerOptions { only_outer_values: true, between: Linking::Always, grouping: GroupingTables::Always(seed + 1), ..without(&[Optimization::ListFunctions]) }, random(seed + 1)),
        (format!("without {one:?}"), without(&[one]), JoinOptions::default()),
        ("groups first now and then".into(), default.clone(), JoinOptions { groups_first: GroupsFirst::Random(seed), ..random(seed + 2) }),
        ("without any optimization".into(), without(&Optimization::ALL), JoinOptions::default()),
        ("tables that can only be read once".into(), default.clone(), JoinOptions::default()),
    ];
    Ways::new(options.into(), seed, tables)
}

/// The usual one, one without each of the optimizations, one without all of them, and one with tables that can only be read once.
fn without_each(seed: u64, tables: &[Vec<TestColumn>]) -> Ways {
    let without = |without: &[Optimization]| OptimizerOptions { without: without.iter().copied().collect(), ..Default::default() };
    let mut options = vec![("usual".to_string(), OptimizerOptions::default())];
    // These also differ in how many rounds of a recursion are planned one by one.
    options.extend(Optimization::ALL.iter().enumerate().map(|(i, one)| (format!("without {one:?}"), OptimizerOptions { first_rounds: Some((i + seed as usize) % 4), ..without(&[*one]) })));
    options.push(("without any optimization".into(), without(&Optimization::ALL)));
    options.push(("tables that can only be read once".into(), OptimizerOptions::default()));
    Ways::new(options.into_iter().map(|(name, options)| (name, options, JoinOptions::default())).collect(), seed, tables)
}

impl Ways {
    /// The tables of the last one can only be read once.
    fn new(options: Vec<(String, OptimizerOptions, JoinOptions)>, seed: u64, tables: &[Vec<TestColumn>]) -> Ways {
        // Every second one runs the rounds of recursions in tiny batches on several threads, although the tables are small. Some also have several keys with the same hash.
        // But there have to be enough different ones, because a few of the queries have very many groups.
        let tiny = RoundOptions { batch: 100, for_one_thread: 0.0, per_morsel: 0.0, series: 5, for_all_threads: 1, part: 3, few: 0 };
        let engine = |(i, (name, optimizer, joins))| {
            let rounds = if i % 2 == 1 { tiny.clone() } else { RoundOptions::default() };
            let hash_mask = if i % 4 == 3 { 0xffff_0000 } else { u32::MAX };
            // All but the first one treat the tables as if they were large.
            let mut random = Random(seed + 1000 * i as u64);
            let (groups, sort, filtering) = if i == 0 { (GroupOptions::default(), SortOptions::default(), Filtering::Adaptive) } else {
                let groups = GroupOptions {
                    strategy: *random.pick(&[Strategy::Adaptive, Strategy::Aggregate, Strategy::Partition]),
                    merge_size: *random.pick(&[1, 1 << 17, usize::MAX]),
                    table_size: 0, many_groups: 1, few_rows: 1 << 20, large_texts: 5000, hash_mask,
                    ..Default::default()
                };
                let sort = SortOptions { part_size: *random.pick(&[100, 1 << 12]), large_texts: 20, ..Default::default() };
                (groups, sort, *random.pick(&[Filtering::First, Filtering::Together, Filtering::Adaptive, Filtering::AnyOrder]))
            };
            // Each partition reserves room for many groups, most of which it never uses.
            let query_memory = if i == 0 { 1 << 30 } else { 2 << 30 };
            // Some of them put everything on disk that they can.
            let spill = if i > 0 && random.below(3) == 0 { all_on_disk(*random.pick(&[1, 4 << 20])) } else { SpillOptions::default() };
            // Most of them store results in chunks of a few rows, which aren't full if a thread goes on somewhere else.
            let results = if i == 0 { ResultOptions::default() } else { *random.pick(&[ResultOptions { chunk: 64, gathered: 0, ..Default::default() }, ResultOptions { chunk: 1 << 10, gathered: 100, ..Default::default() }, ResultOptions::default()]) };
            (name, make_engine(Options { threads: 1 + i % 3, query_memory, optimizer, joins, rounds, results, groups, sort, filtering, spill, ..Default::default() }))
        };
        let mut engines: Vec<(String, Engine)> = options.into_iter().enumerate().map(engine).collect();
        let (last, others) = engines.split_last_mut().unwrap();
        for (_, engine) in others {
            TABLES.iter().zip(tables).for_each(|(name, columns)| engine.add(*name, table(columns)));
        }
        let mut random = Random(seed);
        let files = TABLES.iter().zip(tables).map(|(name, columns)| add_once(&mut last.1, name, columns, seed % 2 == 0, &mut random)).collect();
        Ways { engines, files }
    }
}

/// How queries did.
#[derive(Default)]
struct Outcome {
    /// Those that both can run, or that fail in both.
    same: usize,
    /// These aren't supported, although DuckDB can run them.
    unsupported: Reasons,
    only_fails_in_duckdb: usize,
    /// Those of them that PostgreSQL can run.
    same_as_postgres: usize,
    /// They have a column that isn't grouped, although DuckDB can run them.
    not_grouped: usize,
    /// They only work in DuckDB because nothing needs the value that fails.
    fails_as_written: usize,
    /// These fail in a subquery for a row of a query around it, which may not need that row, or in the condition of a join. It's fine to fail there or not.
    may_fail: usize,
    /// Some take too long, or too much memory, in ways that nobody would choose for them.
    needs_too_much: usize,
    wrong: Reasons,
}

/// How many queries there are for each reason, and the shortest one.
#[derive(Debug, Default)]
struct Reasons(BTreeMap<String, (usize, String)>);

impl Reasons {
    fn add(&mut self, reason: String, query: &str) {
        let (count, shortest) = self.0.entry(reason).or_insert((0, query.into()));
        *count += 1;
        if query.len() < shortest.len() {
            *shortest = query.into();
        }
    }
}

/// Of a panic.
fn message(error: Box<dyn std::any::Any + Send>) -> String {
    error.downcast_ref::<String>().cloned().or(error.downcast_ref::<&str>().map(|error| error.to_string())).unwrap_or_default()
}

/// What DuckDB returns for a query.
struct Expected {
    rows: Result<Vec<Row>, String>,
    /// If something can't be converted, or a subquery has several rows for a value, what it would return with just any of the rows, and with null or a number for what
    /// fails. We can leave out such an error where nothing needs the value, but then it doesn't matter either what it is. For example, `count` may count it or not.
    without_errors: Vec<Vec<Row>>,
}

fn in_duckdb(setup: &str, queries: &[String]) -> Vec<Expected> {
    let all = results(setup, queries);
    let is_about_row = |rows: &Result<Vec<Row>, String>| rows.as_ref().is_err_and(|error| error.contains("More than one row returned by a subquery") || error.contains("Could not convert"));
    let with_null = |query: &String| query.replace(" CAST(CASE", " TRY_CAST(CASE").replace("(CAST(CASE", "(TRY_CAST(CASE");
    let with_number = |query: &String| ["'no'", "'outside'", "'a key'"].iter().fold(query.clone(), |query, fails| query.replace(fails, "'7'"));
    let failing = || queries.iter().zip(&all).filter(|(_, rows)| is_about_row(rows)).map(|(query, _)| query);
    let setup = format!("{setup}SET scalar_subquery_error_on_multiple_rows = false;\n");
    let mut again = [failing().map(with_null).collect::<Vec<_>>(), failing().map(with_number).collect()].map(|queries| results(&setup, &queries).into_iter());
    let mut without_errors = |rows: &Result<Vec<Row>, String>| -> Vec<Vec<Row>> { if is_about_row(rows) { again.iter_mut().filter_map(|again| again.next().expect("it's one of these").ok()).collect() } else { vec![] } };
    all.into_iter().map(|rows| Expected { without_errors: without_errors(&rows), rows }).collect()
}

/// A random query as PostgreSQL takes it. Comments say where the parts of joins are that it doesn't have.
fn for_postgres(query: &str) -> String {
    // There, nulls come first with `DESC`.
    let query = query.replace(" DESC NULLS", " DESCENDING NULLS").replace(" DESC", " DESC NULLS LAST").replace(" DESCENDING NULLS", " DESC NULLS");
    let mut query = query.replace("len(", "cardinality(").replace(" , (", " , LATERAL (");
    while let Some(start) = query.find("/*") {
        let (head, rest) = query[start + 2..].split_once("*/").expect("it ends");
        let (mark, kind) = head.split_once(' ').expect("the first one says what it is");
        let mark = format!("/*{mark}*/");
        let mut parts = rest.splitn(3, &mark);
        let (join, on, after) = (parts.next().unwrap(), parts.next().expect("it has a condition"), parts.next().expect("it ends"));
        let (join, table) = join.split_once("JOIN ").expect("it's a join");
        let on = on.trim().strip_prefix("ON ").expect("it has a condition");
        let new = match kind.split(' ').collect::<Vec<_>>()[..] {
            ["asof", id, ref direction @ ..] => {
                let (is_left, name) = (if join.contains("LEFT") { "LEFT " } else { "" }, id.trim_end_matches(".id"));
                format!("{is_left}JOIN LATERAL (SELECT * FROM {table} WHERE {on} ORDER BY {id} {} LIMIT 1) AS {name} ON true", direction.join(" "))
            }
            [is_there, ..] => {
                let not = if is_there == "anti" { "NOT " } else { "" };
                format!("JOIN LATERAL (SELECT 1 WHERE {not}EXISTS (SELECT 1 FROM {table} WHERE {on})) AS {} ON true", mark.trim_matches(['/', '*']))
            }
            [] => unreachable!("splitting always gives something"),
        };
        query = format!("{}{new}{after}", &query[..start]);
    }
    query
}

/// What PostgreSQL returns, or its error. That's only for machines where it's there, see `local/tools/postgres/run.sh`.
fn in_postgres(tables: &[Vec<TestColumn>], query: &str) -> Result<Vec<Row>, String> {
    static IS_THERE: LazyLock<bool> = LazyLock::new(|| ask_postgres("SELECT 1;\n").is_ok());
    if !*IS_THERE {
        return Err("there's no PostgreSQL".into());
    }
    let table = |(name, columns): (&&str, &Vec<TestColumn>)| {
        let declared: Vec<String> = columns.iter().map(|column| format!("{} {}", column.name, sql_type(column.ty))).collect();
        let value = |column: &TestColumn, row: usize| column.value(row).map_or("NULL".into(), |value| format!("'{value}'"));
        let rows: Vec<String> = (0..columns[0].values.len()).map(|row| format!("({})", columns.iter().map(|column| value(column, row)).collect::<Vec<_>>().join(", "))).collect();
        let insert = if rows.is_empty() { String::new() } else { format!("INSERT INTO {name} VALUES {};\n", rows.join(", ")) };
        format!("CREATE TEMP TABLE {name} ({});\n{insert}", declared.join(", "))
    };
    let setup: String = TABLES.iter().zip(tables).map(table).collect();
    let output = ask_postgres(&format!("{setup}{};\n", for_postgres(query)))?;
    // The names of the columns come first.
    Ok(rows_of(&output).split_off(1))
}

fn ask_postgres(sql: &str) -> Result<String, String> {
    // The tables are too large for an argument.
    static NUMBER: AtomicUsize = AtomicUsize::new(0);
    let directory = Directory::new(&format!("postgres-{}", NUMBER.fetch_add(1, Relaxed)));
    let script = directory.0.join("script.sql");
    std::fs::write(&script, sql).unwrap();
    let program = concat!(env!("CARGO_MANIFEST_DIR"), "/../../local/tools/postgres/run.sh");
    let output = Command::new(program).arg(format!("\\i {}", script.display())).output().map_err(|error| error.to_string())?;
    let [rows, error] = [output.stdout, output.stderr].map(|text| String::from_utf8(text).expect("it's text"));
    if output.status.success() && error.is_empty() { Ok(rows) } else { Err(error) }
}

/// Whether a query really has a value that fails. DuckDB leaves out much of what isn't needed even without its optimizer, such as one side of an `INTERSECT` if the other one
/// is empty. So PostgreSQL has a say as well.
fn fails_as_written(tables: &[Vec<TestColumn>], setup: &str, query: &str) -> bool {
    let is_about_row = |error: &String| error.contains("invalid input syntax for type") || error.contains("more than one row returned by a subquery");
    results(&format!("{setup}PRAGMA disable_optimizer;\n"), &[query.into()])[0].is_err() || in_postgres(tables, query).as_ref().is_err_and(is_about_row)
}

/// Whether each table with values that fail also has the condition that rules them out. Then its query never fails, for any row of the query around it.
fn is_ruled_out(query: &str) -> bool {
    query.split("CAST(CASE WHEN ").skip(1).all(|rest| rest.split_once(" THEN ").is_some_and(|(fails, _)| query.contains(&fails.replace('>', "<="))))
}

/// Whether a random query sorts its result by all columns, so that there's only one right order.
fn is_sorted(query: &str) -> bool {
    query.rsplit(')').next().is_some_and(|end| end.contains(" ORDER BY 1"))
}

/// Runs queries on all engines, and compares them with DuckDB.
fn compare(ways: &Ways, tables: &[Vec<TestColumn>], setup: &str, seed: u64, queries: &[String], expected: Vec<Expected>, outcome: &mut Outcome) {
    let engines = random::some_of(seed, ways.engines.iter().collect());
    for (query, expected) in queries.iter().zip(expected) {
        if is_too_slow(&expected.rows) {
            println!("{query}\n-- takes DuckDB too long");
            outcome.needs_too_much += 1;
            continue;
        }
        for (number, (way, engine)) in engines.iter().enumerate() {
            let named = format!("{query} -- {way}, seed {seed}");
            // To find a query that crashes, or never ends.
            if std::env::var_os("SUBQUERY_PRINT").is_some() {
                println!("{named}");
            }
            ways.files.iter().for_each(|file| file.start());
            // Large ones take up to 10 seconds without any optimization, and longer next to other tests.
            let start = Instant::now();
            let ours = catch_unwind(AssertUnwindSafe(|| query_in_time(engine, query, 60)));
            if start.elapsed() > Duration::from_secs(5) {
                println!("{:?} for {named}", start.elapsed());
            }
            let ours = match ours {
                Ok(ours) => ours,
                Err(error) => {
                    let error = message(error);
                    if error.contains(TOO_LONG) {
                        // The first way is the usual one. If that takes too long, all others probably do as well.
                        assert!(number > 0, "{named}: {error}");
                        outcome.needs_too_much += 1;
                    } else {
                        outcome.wrong.add(error, &named);
                    }
                    continue;
                }
            };
            let expected = match (&expected.without_errors[..], &ours) {
                (all @ [first, ..], Ok(ours)) => {
                    let sorted = |mut rows: Vec<Row>| {
                        rows.sort();
                        rows
                    };
                    let ours = sorted(cells(ours));
                    &Ok(all.iter().find(|rows| sorted(rows.to_vec()) == ours).unwrap_or(first).clone())
                }
                _ => &expected.rows,
            };
            match (expected, ours) {
                (Ok(_), Err(runtime::Error::Compiler(compiler::Error::Unsupported(reason)))) => {
                    outcome.unsupported.add(reason, query);
                }
                // DuckDB leaves out other errors than we do. But we mustn't add any.
                (Ok(_), Err(runtime::Error::Compiler(compiler::Error::SeveralRows | compiler::Error::NotConverted(_)))) if fails_as_written(tables, setup, query) => outcome.fails_as_written += 1,
                (Ok(_), Err(runtime::Error::Compiler(compiler::Error::NotConverted(message)))) if !is_ruled_out(query) || message.contains("outside") || message.contains("a key") => outcome.may_fail += 1,
                // The error doesn't say for which row. So look at some of these by hand.
                (Ok(_), Err(runtime::Error::Compiler(compiler::Error::SeveralRows))) => {
                    println!("{named}\n-- a value has several rows, maybe for an outer row that isn't needed");
                    outcome.may_fail += 1;
                }
                // An aggregate that's only about a query further out belongs there, so that one is grouped. DuckDB doesn't always notice, but PostgreSQL does.
                (Ok(_), Err(runtime::Error::Compiler(compiler::Error::NotGrouped(_)))) if in_postgres(tables, query).is_err() => outcome.not_grouped += 1,
                // Without some of the optimizations, a few have billions of rows on the way. And random conditions can be so deep within each other that nobody plans them.
                (Ok(_), Err(error @ (runtime::Error::QueryMemory(_) | runtime::Error::Compiler(compiler::Error::TooLarge)))) => {
                    println!("{named}\n-- {error}");
                    outcome.needs_too_much += 1;
                }
                (Ok(rows), ours) => match catch_unwind(AssertUnwindSafe(|| {
                    let sorted = if is_sorted(query) { ours.as_ref().ok().map(cells) } else { None };
                    check(&named, ours, rows);
                    assert!(sorted.is_none_or(|ours| ours == *rows), "{named}: the rows have another order");
                })) {
                    Ok(()) => outcome.same += 1,
                    Err(error) => {
                        let error = message(error);
                        let reason = error.strip_prefix(&named).unwrap_or(&error);
                        outcome.wrong.add(if reason.contains(" rows instead of ") { "other rows".into() } else { reason.into() }, &error);
                    }
                },
                (Err(_), Err(_)) => outcome.same += 1,
                (Err(theirs), ours) => {
                    // The other ways only have to do the same as the usual one.
                    if number > 0 {
                        continue;
                    }
                    let rows = match in_postgres(tables, query) {
                        Ok(rows) => rows,
                        Err(error) => {
                            println!("{query}\n-- only fails in DuckDB: {theirs}\n-- in PostgreSQL: {error}");
                            outcome.only_fails_in_duckdb += 1;
                            continue;
                        }
                    };
                    match catch_unwind(AssertUnwindSafe(|| check(&named, ours, &rows))) {
                        Ok(()) => outcome.same_as_postgres += 1,
                        Err(error) => outcome.wrong.add("other rows than in PostgreSQL".into(), &message(error)),
                    }
                }
            }
        }
    }
}

/// A stored result filters a subquery by a key that can't be calculated for all of its rows. What rules the others out is only in the query around both.
#[test]
fn filters_by_keys_that_fail_for_other_rows() {
    let column = |name: &str, rows: i64, value: &dyn Fn(i64) -> i64| (name.to_string(), MemoryColumn::int64(&(1..=rows).map(value).collect::<Vec<_>>()));
    let mut engine = make_engine(Options { record: true, ..Default::default() });
    engine.add("small", MemoryTable::new(vec![column("i", 30, &|i| i), column("large", 30, &|i| if i > 20 { i64::MAX } else { 100 })]));
    engine.add("many", MemoryTable::new(vec![column("k", 200_000, &|i| i % 20_000)]));
    // For the last one, nobody can tell before for which rows it fails.
    for (key, can_filter) in [("few.s::INTEGER", true), ("(few.s || '0')::INTEGER // 10", true), ("few.i * few.large", false)] {
        for join in ["JOIN", "LEFT JOIN"] {
            let run = |most: i64| engine.query(&format!(
                "WITH few AS (SELECT i, CASE WHEN i > 20 THEN 'no' ELSE (i * 100)::VARCHAR END AS s, max(large) AS large FROM small GROUP BY i)
                SELECT count(*), sum(n)::BIGINT, (SELECT count(*) FROM few) FROM few {join} (SELECT k, count(*) AS n FROM many GROUP BY k) AS b ON {key} = b.k WHERE few.i <= {most}"
            ));
            let result = run(20).unwrap_or_else(|error| panic!("{key} with {join}: {error}"));
            assert_eq!(rows(&result), [[Some(20), Some(200), Some(30)]], "{key} with {join}");
            let is_filtered = result.record.iter().any(|note| note.text.contains("(many semi"));
            assert_eq!(is_filtered, can_filter, "{key} with {join}");
            // This one isn't ruled out.
            assert!(matches!(run(21), Err(Error::Compiler(error)) if error.is_about_row()), "{key} with {join}");
        }
    }
}

/// For looking at a single query, with the tables of `SUBQUERY_SEED`, and one of the [`all_ways`] in `SUBQUERY_WAY`: prints our rows and DuckDB's for each of the lines in
/// `SUBQUERY_SQL`.
#[test]
#[ignore]
fn try_queries() {
    let seed = std::env::var("SUBQUERY_SEED").map_or(1, |seed| seed.parse().unwrap());
    let queries: Vec<String> = std::env::var("SUBQUERY_SQL").unwrap().lines().map(String::from).collect();
    let tables = random_tables(&mut Random(seed));
    let directory = Directory::new("subqueries-try");
    let setup = setup(&tables, &directory);
    let ways = all_ways(seed, &tables);
    let (_, engine) = &ways.engines[std::env::var("SUBQUERY_WAY").map_or(0, |way| way.parse().unwrap())];
    for (query, expected) in queries.iter().zip(results(&setup, &queries)) {
        let sorted = |mut rows: Vec<Row>| {
            rows.sort();
            rows.iter().take(500).map(|row| row.iter().map(|cell| format!("{cell:?} ")).collect::<String>() + "\n").collect::<String>()
        };
        ways.files.iter().for_each(|file| file.start());
        println!("-- {query}\n{}\n-- DuckDB\n{}", engine.query(query).map_or_else(|error| error.to_string(), |result| sorted(cells(&result))), expected.map_or_else(|error| error, sorted));
    }
}

/// Random queries over tables with these names, with and without each of the optimizations. For longer hunts, there are `SUBQUERY_SEED` and `SUBQUERY_SETS`.
pub fn compare_without_each(name: &str, query: impl Fn(&mut Random, &[&str]) -> String) {
    let outcome = compare_random(name, without_each, |random| (0..100).map(|_| query(random, &TABLES)).collect());
    let Outcome { same, unsupported, only_fails_in_duckdb, may_fail, needs_too_much, wrong, .. } = outcome;
    println!("{same} are the same, and {only_fails_in_duckdb} only fail in DuckDB");
    assert!(wrong.0.is_empty(), "these are wrong: {wrong:#?}");
    assert!(unsupported.0.is_empty(), "{unsupported:#?}");
    assert_eq!(may_fail, 0);
    assert!(same > 100 * needs_too_much, "{needs_too_much} of them need too much memory or time");
}

fn random_subqueries(correlated: Correlated, has_lists: bool) {
    // Those with lists have more tables, so there are fewer of them, and they are nested less.
    let (count, depths) = if has_lists { (50, 5) } else { (100, 6) };
    let queries = |random: &mut Random| (0..count).map(|i| Generator { random, correlated, has_lists, aliases: 0, named: vec![] }.statement(i % depths)).collect();
    let Outcome { same, unsupported, only_fails_in_duckdb, same_as_postgres, not_grouped, fails_as_written, may_fail, needs_too_much, wrong } = compare_random(&format!("{correlated:?}-{has_lists}"), all_ways, queries);
    println!("{same} are the same, {same_as_postgres} are the same as in PostgreSQL, {only_fails_in_duckdb} only fail in DuckDB, {fails_as_written} only don't fail there because nothing needs a value, {may_fail} fail where that's fine, and these aren't supported: {unsupported:#?}");
    assert!(wrong.0.is_empty(), "these are wrong: {wrong:#?}");
    assert!(same > 10 * only_fails_in_duckdb, "too many of them fail in DuckDB");
    assert!(same > 200 * not_grouped, "{not_grouped} of them have a column that isn't grouped");
    assert!(same > 50 * fails_as_written, "{fails_as_written} of them fail although nothing needs a value");
    assert!(same > 200 * may_fail, "{may_fail} of them fail where that's fine, but that should be rare");
    assert!(same > 100 * needs_too_much, "{needs_too_much} of them need too much memory or time");
}

/// `SUBQUERY_SEED` and `SUBQUERY_SETS` are for longer hunts.
fn compare_random(name: &str, ways: fn(u64, &[Vec<TestColumn>]) -> Ways, queries: impl Fn(&mut Random) -> Vec<String>) -> Outcome {
    let mut outcome = Outcome::default();
    for seed in random::seeds("SUBQUERY_SEED", "SUBQUERY_SETS", 6) {
        let mut random = Random(seed);
        let tables = random_tables(&mut random);
        let directory = Directory::new(&format!("subqueries-test-{name}-{seed}"));
        let setup = setup(&tables, &directory);
        let ways = ways(seed, &tables);
        let queries = queries(&mut random);
        println!("seed {seed}");
        compare(&ways, &tables, &setup, seed, &queries, in_duckdb(&setup, &queries), &mut outcome);
    }
    outcome
}

#[test]
fn random_subqueries_on_their_own() {
    random_subqueries(Correlated::Never, false);
}

#[test]
fn random_subqueries_that_depend_on_others() {
    random_subqueries(Correlated::Always, false);
}

/// Values of lists and words of texts from the queries around them, which get a number.
#[test]
fn random_subqueries_over_lists() {
    random_subqueries(Correlated::Always, true);
}

// ---- Fixed queries ----

/// Compares each of these with DuckDB, on several sets of random tables. All of them have to be supported.
pub fn compare_fixed(name: &str, queries: &[&str]) {
    compare_rewritten(name, &queries.iter().map(|query| (*query, *query)).collect::<Vec<_>>());
}

/// The same with and without each of the optimizations.
pub fn compare_fixed_without_each(name: &str, queries: &[&str]) {
    compare_in(name, 2, without_each, &queries.iter().map(|query| (*query, *query)).collect::<Vec<_>>());
}

/// The same as [`compare_fixed`] with another query for DuckDB, if it can't run the first one.
pub fn compare_rewritten(name: &str, queries: &[(&str, &str)]) {
    compare_in(name, 6, all_ways, queries);
}

fn compare_in(name: &str, sets: u64, all_ways: fn(u64, &[Vec<TestColumn>]) -> Ways, queries: &[(&str, &str)]) {
    let (queries, others): (Vec<String>, Vec<String>) = queries.iter().map(|(query, other)| (query.to_string(), other.to_string())).unzip();
    let mut outcome = Outcome::default();
    for seed in random::seeds("SUBQUERY_SEED", "SUBQUERY_SETS", sets) {
        let tables = random_tables(&mut Random(seed));
        let directory = Directory::new(&format!("subqueries-{name}-{seed}"));
        let setup = setup(&tables, &directory);
        let ways = all_ways(seed, &tables);
        compare(&ways, &tables, &setup, seed, &queries, in_duckdb(&setup, &others), &mut outcome);
    }
    let Outcome { unsupported, only_fails_in_duckdb, fails_as_written, may_fail, needs_too_much, wrong, .. } = outcome;
    assert!(wrong.0.is_empty(), "these are wrong: {wrong:#?}");
    assert!(unsupported.0.is_empty(), "{unsupported:#?}");
    assert_eq!([only_fails_in_duckdb, fails_as_written, may_fail, needs_too_much], [0; 4]);
}

/// Subqueries over a list or the words of a text from the query around them. Lists can be null or empty, and several rows have the same one.
#[test]
fn over_lists_of_the_outer_query() {
    let queries = [
        // Something about the values.
        "SELECT id, (SELECT max(v) FROM unnest(g.l) AS u(v)), (SELECT count(DISTINCT v) FROM unnest(g.l) AS u(v)), (SELECT sum(v) FROM unnest(g.n) AS u(v)) FROM g",
        "SELECT id, (SELECT array_agg(v ORDER BY v DESC) FROM unnest(g.l) AS u(v)), (SELECT string_agg(v, '-' ORDER BY v) FROM unnest(g.l) AS u(v) WHERE v > 1) FROM g",
        "SELECT id, (SELECT count(*) FROM unnest(g.l) AS u(v)), (SELECT count(*) + len(g.l) FROM unnest(g.l) AS u(v) HAVING count(*) > 1) FROM g",
        "SELECT id, (SELECT count(DISTINCT w) FROM unnest(string_to_array(g.s || ' w', ' ')) AS u(w)), (SELECT max(length(w)) || g.s FROM unnest(string_to_array(g.s || ' w', ' ')) AS u(w)) FROM g",
        // A single row, and the first ones in an order.
        "SELECT id, (SELECT v FROM unnest(g.l) AS u(v) ORDER BY v LIMIT 1), (SELECT v FROM unnest(g.l) AS u(v) ORDER BY v DESC NULLS LAST LIMIT 1 OFFSET 1) FROM g",
        "SELECT id, (SELECT v + g.x FROM unnest(g.l) WITH ORDINALITY AS u(v, place) WHERE place = 2) FROM g",
        "SELECT g.id, t.v, t.place FROM g, LATERAL (SELECT v, place FROM unnest(g.l) WITH ORDINALITY AS u(v, place) ORDER BY v, place LIMIT 2) AS t",
        // Conditions.
        "SELECT id FROM g WHERE EXISTS (SELECT * FROM unnest(g.l) AS u(v) WHERE v > g.x)",
        "SELECT id FROM g WHERE NOT EXISTS (SELECT * FROM unnest(g.l) AS u(v) WHERE v = 3)",
        "SELECT id, x IN (SELECT v FROM unnest(g.l) AS u(v)), 3 NOT IN (SELECT v FROM unnest(g.n) AS u(v)), x > ALL (SELECT v FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id FROM g WHERE x < (SELECT avg(v) FROM unnest(g.l) AS u(v)) AND (SELECT count(*) FROM unnest(g.l) AS u(v)) > 1",
        "SELECT id, 3 IN (SELECT unnest(g.l)), x IN (SELECT unnest(g.n)), EXISTS (SELECT unnest(g.l)), k IN (SELECT v FROM unnest(g.l) AS u(v) WHERE v < g.x) FROM g",
        "SELECT id, (SELECT max(v) FROM unnest(g.l) AS u(v)), (SELECT min(v) FROM unnest(g.l) AS u(v) WHERE v > 0) FROM g WHERE EXISTS (SELECT * FROM unnest(g.l) AS u(v) WHERE v < 5) AND 3 IN (SELECT v FROM unnest(g.n) AS u(v))",
        "SELECT id FROM g WHERE EXISTS (SELECT * FROM unnest(g.l) AS u(v) JOIN b ON b.k = v WHERE b.x > 5) OR 7 IN (SELECT b.x FROM unnest(g.l) AS u(v) JOIN b ON b.k = v)",
        "SELECT id FROM g WHERE x NOT IN (SELECT b.x FROM unnest(g.l) AS u(v) JOIN b ON b.k = v) AND NOT EXISTS (SELECT * FROM unnest(g.n) AS u(v), b WHERE b.m = v AND b.x > 25)",
        "SELECT k, count(*) FROM g WHERE EXISTS (SELECT * FROM unnest(g.l) AS u(v), unnest(g.n) AS o(w) WHERE v = w) GROUP BY k HAVING max(x) IN (SELECT v FROM unnest([25, 26, 27, 28, 29, k]) AS u(v))",
        "SELECT p.id, q.id FROM g AS p LEFT JOIN g AS q ON p.k = q.k AND q.x IN (SELECT v FROM unnest(p.l) AS u(v))",
        "SELECT p.id, q.id FROM g AS p LEFT JOIN g AS q ON p.k = q.k AND (SELECT count(*) FROM unnest(q.l) AS u(v)) > 1",
        // Joined with other tables.
        "SELECT id, (SELECT count(*) FROM unnest(g.l) AS u(v) JOIN b ON b.k = u.v), (SELECT max(b.s) FROM b, unnest(g.l) AS u(v) WHERE b.x < u.v AND b.m = g.m) FROM g",
        "SELECT id, (SELECT count(b.id) FROM unnest(g.l) AS u(v) LEFT JOIN b ON b.k = u.v AND b.x < g.x) FROM g",
        "SELECT id, (SELECT count(*) FROM b FULL JOIN (SELECT v FROM unnest(g.l) AS u(v)) AS t ON b.k = t.v AND b.m = g.m) FROM g",
        // The list itself is needed after grouping.
        "SELECT g.id, t.* FROM g, LATERAL (SELECT v % 2, count(*), len(g.l), g.s FROM unnest(g.l) AS u(v) GROUP BY v % 2) AS t",
        "SELECT g.id, t.* FROM g, LATERAL (SELECT v % 2, count(*), g.l FROM unnest(g.l) AS u(v) GROUP BY v % 2 HAVING count(*) < len(g.l)) AS t",
        "SELECT g.id, t.* FROM g, LATERAL (SELECT v, (SELECT max(w) FROM unnest(g.l) AS m(w) WHERE w <> v) FROM unnest(g.l) AS u(v) GROUP BY v) AS t",
        "SELECT g.id, t.* FROM g, LATERAL (SELECT v, count(*), grouping(v) FROM unnest(g.l) AS u(v) GROUP BY ROLLUP (v)) AS t",
        "SELECT g.id, t.* FROM g, LATERAL (SELECT DISTINCT v, g.l FROM unnest(g.l) AS u(v)) AS t",
        "SELECT g.id, t.* FROM g, LATERAL (SELECT v, count(*) OVER (PARTITION BY v), rank() OVER (ORDER BY v), len(g.l) FROM unnest(g.l) AS u(v)) AS t",
        "SELECT g.id, t.* FROM g, LATERAL (SELECT v % 2, count(*) FROM unnest(g.l) AS u(v) GROUP BY v % 2 HAVING EXISTS (SELECT * FROM unnest([1, 5]) AS o(w) WHERE w < g.x)) AS t",
        // A list that's calculated from a column that isn't the first one of a stored result.
        "SELECT (SELECT v FROM unnest(q.o) AS u(v)) FROM (SELECT k FROM c) AS p JOIN (SELECT *, [k % 2] AS o FROM e) AS q ON p.k = q.k",
        // Subqueries within each other, over the same list, over several, or over only one of them.
        "SELECT id, (SELECT sum(v - (SELECT min(w) FROM unnest(g.l) AS m(w))) FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id, (SELECT sum(v - (SELECT min(w) FROM unnest(g.l) AS m(w))) FROM unnest(g.n) AS u(v) WHERE v < g.x) FROM g",
        "SELECT id, (SELECT sum((SELECT count(*) FROM unnest(g.l) AS m(w) WHERE w < v)) FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id, (SELECT max((SELECT count(*) FROM unnest(string_to_array(w || ' ' || g.s, ' ')) AS m(x))) FROM unnest(string_to_array(g.s || ' w', ' ')) AS u(w)) FROM g",
        "SELECT id, (SELECT max((SELECT sum((SELECT count(*) FROM unnest(g.l) AS o(z) WHERE z < v AND z <> w)) FROM unnest(g.l) AS m(w))) FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id, (SELECT count(*) FROM (SELECT DISTINCT v FROM unnest(g.l) AS u(v)) AS t WHERE t.v > g.x) FROM g",
        "SELECT id, (SELECT count(*) FROM (SELECT v FROM unnest(g.l) AS u(v) ORDER BY v LIMIT 2) AS t JOIN (SELECT v FROM unnest(g.n) AS u(v) ORDER BY v LIMIT 2) AS o ON t.v <> o.v WHERE t.v > g.x) FROM g",
        "SELECT g.id, t.v, r.n FROM g, LATERAL (SELECT max(v) AS v FROM unnest(g.l) AS u(v)) AS t, LATERAL (SELECT count(*) AS n FROM unnest(g.l) AS u(v) WHERE u.v < t.v) AS r",
        // Set operations, and a recursion.
        "SELECT id, (SELECT count(*) FROM (SELECT v FROM unnest(g.l) AS u(v) UNION SELECT v FROM unnest(g.n) AS u(v)) AS t) FROM g",
        "SELECT id, (SELECT count(*) FROM (SELECT v FROM unnest(g.l) AS u(v) EXCEPT ALL SELECT v FROM unnest(g.n) AS u(v) WHERE v < g.x) AS t) FROM g",
        "SELECT id, (WITH RECURSIVE r(n) AS (SELECT v FROM unnest(g.l) AS u(v) UNION SELECT n - 7 FROM r WHERE n > 0 AND n < len(g.l) * 10) SELECT count(*) FROM r) FROM g",
        // Values that come from an outer join can be null because there's no match.
        "SELECT a.id, (SELECT count(*) FROM unnest(g.l) AS u(v)), (SELECT coalesce(max(v), -1) FROM unnest(g.l) AS u(v)) FROM a LEFT JOIN g ON a.id = g.id + 3",
        // Groups of the outer query.
        "SELECT k, (SELECT max(v) - min(v) FROM unnest(t.a) AS u(v)) FROM (SELECT k, array_agg(x ORDER BY id) AS a FROM g GROUP BY k) AS t",
        "SELECT l, count(*), (SELECT count(DISTINCT v) FROM unnest(l) AS u(v)) FROM g GROUP BY l",
    ];
    let with = "WITH g AS (SELECT *, [k % 3, x, k][m:] AS l, CASE WHEN id % 4 < 3 THEN [m::INTEGER, 3, NULL] END AS n FROM a)";
    let queries: Vec<String> = queries.iter().map(|query| format!("{with} {query}")).collect();
    compare_fixed("over-lists", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// Those that are the same as a function of the list, in all the ways in which that can go wrong: lists that are null or empty, nulls in them, several rows where only one is fine, and errors
/// that nobody needs.
#[test]
fn functions_of_lists() {
    let queries = [
        // `ARRAY(...)`
        "SELECT id, ARRAY(SELECT v + 1 FROM unnest(g.l) AS u(v)), ARRAY(SELECT v FROM unnest(g.l) AS u(v) WHERE v > g.x), ARRAY(SELECT v * g.k FROM unnest(g.n) AS u(v) WHERE v < 5) FROM g",
        "SELECT id, ARRAY(SELECT v FROM unnest(g.l) AS u(v) ORDER BY v DESC), ARRAY(SELECT v FROM unnest(g.l) AS u(v) ORDER BY v NULLS FIRST), ARRAY(SELECT v FROM unnest(g.w) AS u(v) ORDER BY v) FROM g",
        "SELECT id, ARRAY(SELECT v + place FROM unnest(g.l) WITH ORDINALITY AS u(v, place) ORDER BY place DESC), ARRAY(SELECT place FROM unnest(g.w) WITH ORDINALITY AS u(v, place) ORDER BY v, place) FROM g",
        "SELECT id, ARRAY(SELECT v FROM unnest(g.w) AS u(v) ORDER BY length(v), v), ARRAY(SELECT v FROM unnest(g.w) AS u(v) ORDER BY v LIMIT 2), ARRAY(SELECT DISTINCT v FROM unnest(g.w) AS u(v) ORDER BY v) FROM g",
        "SELECT id, ARRAY(SELECT v::DOUBLE / 4 FROM unnest(g.l) AS u(v) ORDER BY 1), ARRAY(SELECT {'a': v, 'b': g.s} FROM unnest(g.l) AS u(v) WHERE v > 3) FROM g",
        // Aggregates
        "SELECT id, (SELECT array_agg(v) FROM unnest(g.l) AS u(v)), (SELECT array_agg(v) FILTER (WHERE v IS NOT NULL) FROM unnest(g.l) AS u(v)), (SELECT array_agg(v ORDER BY v DESC) FILTER (WHERE v > 3) FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id, (SELECT sum(v * g.k) FROM unnest(g.l) AS u(v) WHERE v > 3), (SELECT avg(v) FROM unnest(g.n) AS u(v)), (SELECT max(v) - min(v) + count(*) FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id, (SELECT count(*) FROM unnest(g.l) AS u(v) WHERE v > 3), (SELECT count(v) FROM unnest(g.n) AS u(v)), (SELECT count(*) FILTER (WHERE v > g.x) FROM unnest(g.l) AS u(v)), (SELECT count(DISTINCT v) FROM unnest(g.w) AS u(v)) FROM g",
        "SELECT id, (SELECT string_agg(v, ', ') FROM unnest(g.w) AS u(v)), (SELECT string_agg(upper(v), '' ORDER BY v DESC) FROM unnest(g.w) AS u(v) WHERE v <> ''), (SELECT string_agg(v::VARCHAR, '-') FROM unnest(g.n) AS u(v)) FROM g",
        "SELECT id, (SELECT max(v) FROM unnest(g.w) AS u(v)), (SELECT min(v) FROM unnest(g.w) AS u(v)), (SELECT bool_or(v > 3) FROM unnest(g.l) AS u(v)), (SELECT bool_and(v > 3) FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id, (SELECT sum(v * 0.5) FROM unnest(g.l) AS u(v)), (SELECT max(v + 0.25) FROM unnest(g.l) AS u(v)), (SELECT sum(v::DOUBLE) FROM unnest(g.l) AS u(v)), (SELECT sum(DISTINCT v) FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id, (SELECT sum(v) FROM unnest([g.money, g.money, 1.5]) AS u(v)), (SELECT avg(v) FROM unnest([g.money, 1.5]) AS u(v)), (SELECT sum(v * v) FROM unnest([g.money, 1.5]) AS u(v)) FROM g",
        "SELECT id, round((SELECT stddev(v) FROM unnest(g.l) AS u(v)), 6), round((SELECT var_pop(v) FROM unnest(g.l) AS u(v)), 6), (SELECT median(v) FROM unnest(g.l) AS u(v)), (SELECT bit_or(v) FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT id, (SELECT first(v) FROM unnest(g.l) AS u(v) WHERE v > 2), (SELECT last(v) FROM unnest(g.l) AS u(v)), (SELECT any_value(v) FROM unnest(g.n) AS u(v)), (SELECT arg_max(v, -place) FROM unnest(g.w) WITH ORDINALITY AS u(v, place)) FROM g",
        "SELECT id, (SELECT sum(v) FROM unnest(g.l) AS u(v) HAVING count(*) > 1), (SELECT count(*) FROM unnest(g.l) AS u(v) LIMIT 0), (SELECT count(*) FROM unnest(g.l) AS u(v) OFFSET 1), (SELECT 5 FROM unnest(g.l) AS u(v) HAVING true) FROM g",
        "SELECT id, 2 IN (SELECT count(*) FROM unnest(g.l) AS u(v)), EXISTS (SELECT sum(v) FROM unnest(g.l) AS u(v)), EXISTS (SELECT sum(v) FROM unnest(g.l) AS u(v) HAVING max(v) > 5), g.k > ALL (SELECT max(v) FROM unnest(g.l) AS u(v)) FROM g",
        // Single rows
        "SELECT id, (SELECT v FROM unnest(g.l) AS u(v) LIMIT 1), (SELECT v FROM unnest(g.l) AS u(v) ORDER BY v DESC LIMIT 1), (SELECT v FROM unnest(g.w) AS u(v) ORDER BY length(v), v LIMIT 1 OFFSET 1), (SELECT v FROM unnest(g.w) AS u(v) LIMIT 0) FROM g",
        "SELECT id, (SELECT v FROM unnest(g.l) WITH ORDINALITY AS u(v, place) WHERE place = 2), (SELECT upper(v) FROM unnest(g.w) WITH ORDINALITY AS u(v, place) WHERE place = g.k) FROM g",
        "SELECT id, (SELECT p.value FROM unnest(g.p) AS u(p) WHERE p.key = 'x'), (SELECT p.value + g.k FROM unnest(g.p) AS u(p) WHERE p.key = 'm' AND p.value > 1), (SELECT p FROM unnest(g.p) AS u(p) WHERE p.key = 'x') FROM g",
        // Conditions
        "SELECT id, EXISTS (SELECT 1 FROM unnest(g.l) AS u(v)), EXISTS (SELECT 1 FROM unnest(g.w) AS u(v) WHERE v = 'one'), NOT EXISTS (SELECT 1 FROM unnest(g.l) AS u(v) WHERE v > g.x OR v IS NULL) FROM g",
        "SELECT id, x IN (SELECT v FROM unnest(g.l) AS u(v)), x NOT IN (SELECT v FROM unnest(g.n) AS u(v)), s IN (SELECT v FROM unnest(g.w) AS u(v)), k > ALL (SELECT v FROM unnest(g.l) AS u(v) WHERE v < 9), k <> ANY (SELECT v FROM unnest(g.n) AS u(v)) FROM g",
        "SELECT id, x / 2 IN (SELECT v FROM unnest(g.l) AS u(v)), money IN (SELECT v FROM unnest(g.l) AS u(v)) FROM g",
        "SELECT count(*) FROM g WHERE x NOT IN (SELECT v FROM unnest(g.n) AS u(v)) OR NOT (k < ALL (SELECT v FROM unnest(g.l) AS u(v)))",
        "SELECT id, EXISTS (SELECT 1 FROM unnest(g.l) AS u(v) WHERE v = (SELECT max(k) FROM b)), EXISTS (SELECT 1 FROM unnest(g.l) AS u(v) WHERE g.k < v), EXISTS (SELECT 1 FROM unnest(g.w) AS u(v) WHERE v >= g.s), EXISTS (SELECT 1 FROM unnest(g.p) AS u(p) WHERE p.key = 'm') FROM g",
        // Structs
        "SELECT id, (SELECT sum(p.value) FROM unnest(g.p) AS u(p) WHERE p.key <> 'x'), (SELECT string_agg(p.key || '=' || p.value, ';' ORDER BY p.value, p.key) FROM unnest(g.p) AS u(p)), ARRAY(SELECT p FROM unnest(g.p) AS u(p) WHERE p.value > 3) FROM g",
        "SELECT id, (SELECT count(p) FROM unnest(g.p) AS u(p)), (SELECT count(*) FROM unnest(g.p) AS u(p) WHERE p.value IS NULL), EXISTS (SELECT 1 FROM unnest(g.p) AS u(p) WHERE p.key = 'x' AND p.value = g.x) FROM g",
        // Others within them, and several ones together.
        "SELECT id, ARRAY(SELECT (SELECT sum(w) FROM unnest(g.n) AS m(w) WHERE w > v) FROM unnest(g.l) WITH ORDINALITY AS u(v, place) ORDER BY place), (SELECT count(*) FROM unnest(g.l) AS u(v) WHERE EXISTS (SELECT 1 FROM unnest(g.n) AS m(w) WHERE w = v)) FROM g",
        "SELECT id, (SELECT count(*) FROM unnest(g.l) AS u(v) WHERE v > (SELECT avg(x) FROM b)) FROM g",
        // In `FROM`
        "SELECT g.id, t.* FROM g, LATERAL (SELECT min(v) AS a, max(v) AS b, count(*) AS n FROM unnest(g.l) AS u(v)) AS t",
        "SELECT g.id, t.* FROM g LEFT JOIN LATERAL (SELECT sum(v) AS a, 1 AS one FROM unnest(g.l) AS u(v) WHERE v > g.k) AS t ON true",
        "SELECT g.id, t.* FROM g LEFT JOIN LATERAL (SELECT sum(v) AS a, 1 AS one FROM unnest(g.l) AS u(v) HAVING count(*) > 2) AS t ON true",
        "SELECT g.id, t.* FROM g LEFT JOIN LATERAL (SELECT sum(v) AS a, 1 AS one FROM unnest(g.l) AS u(v)) AS t ON t.a > g.x",
        "SELECT g.id, t.a, b.id FROM g JOIN LATERAL (SELECT max(v) AS a FROM unnest(g.l) AS u(v) HAVING count(*) > 1) AS t ON t.a > 2 JOIN b ON b.k = t.a",
        // Many rows with the same list
        "SELECT g.id, ARRAY(SELECT v + 1 FROM unnest(t.l) AS u(v) WHERE v > 3), ARRAY(SELECT v + g.k FROM unnest(t.l) AS u(v)), ARRAY(SELECT upper(v) || '!' FROM unnest(t.s) AS u(v)), (SELECT p.value FROM unnest(g.p) AS u(p) WHERE p.key = 'x')
            FROM g JOIN (SELECT k, array_agg(x ORDER BY id) AS l, array_agg(s ORDER BY id) AS s FROM b GROUP BY k) AS t ON t.k = g.k",
        // Where they are
        "SELECT (SELECT max(v) FROM unnest(g.l) AS u(v)) AS most, count(*), sum((SELECT count(*) FROM unnest(g.n) AS u(v))) FROM g GROUP BY most HAVING sum((SELECT sum(v) FROM unnest(g.l) AS u(v))) > 5",
        "SELECT k, (SELECT max(v) FROM unnest(array_agg(x)) AS u(v) WHERE v < 10) FROM g GROUP BY k HAVING EXISTS (SELECT 1 FROM unnest(array_agg(m)) AS u(v) WHERE v > k)",
        "SELECT g.id, b.id FROM g LEFT JOIN b ON g.k = b.k AND EXISTS (SELECT 1 FROM unnest(g.l) AS u(v) WHERE v = b.x)",
        "SELECT id, row_number() OVER (ORDER BY (SELECT max(v) FROM unnest(g.l) AS u(v)), id) FROM g ORDER BY (SELECT min(v) FROM unnest(g.l) AS u(v)), id LIMIT 7",
        // What can fail only does for rows that are needed.
        "SELECT id, (SELECT sum(v::INTEGER) FROM unnest(g.t) AS u(v) WHERE v <> 'no'), ARRAY(SELECT v::INTEGER FROM unnest(g.t) AS u(v) WHERE v <> 'no' AND v::INTEGER > 2) FROM g",
        "SELECT id, CASE WHEN x <= 20 THEN (SELECT sum(v::INTEGER) FROM unnest(g.t) AS u(v)) END, CASE WHEN x <= 20 THEN ARRAY(SELECT v::INTEGER FROM unnest(g.t) AS u(v)) END FROM g",
        "SELECT id, (SELECT sum(v::INTEGER) FROM unnest(g.t) AS u(v)), (SELECT string_agg((v::INTEGER + 1)::VARCHAR, ',') FROM unnest(g.t) AS u(v)) FROM g WHERE x <= 20",
        "SELECT id, CASE WHEN len(l) < 2 THEN (SELECT v FROM unnest(g.l) AS u(v)) END, CASE WHEN len(w) < 2 THEN (SELECT v || '!' FROM unnest(g.w) AS u(v)) END FROM g",
    ];
    let with = "WITH g AS (SELECT *, [k % 3, x, k][m:] AS l, CASE WHEN id % 4 < 3 THEN [m::INTEGER, 3, NULL] END AS n, [s, 'one', NULL, 'two'][m:] AS w,
        [{'key': 'x', 'value': x}, {'key': 'm', 'value': m}, {'key': 'k', 'value': k}][m:] AS p, [k::VARCHAR, CASE WHEN x > 20 THEN 'no' ELSE x::VARCHAR END] AS t FROM a)";
    // DuckDB can't do this with several values.
    let (is_in, written_out) = (
        "SELECT id, (k, 'x') IN (SELECT p.value, p.key FROM unnest(g.p) AS u(p)) FROM g",
        "SELECT id, CASE WHEN EXISTS (SELECT 1 FROM unnest(g.p) AS u(p) WHERE k = p.value AND p.key = 'x') THEN true WHEN EXISTS (SELECT 1 FROM unnest(g.p) AS u(p) WHERE (k = p.value AND p.key = 'x') IS NULL) THEN NULL ELSE false END FROM g",
    );
    let queries: Vec<[String; 2]> = queries.iter().map(|query| (*query, *query)).chain([(is_in, written_out)]).map(|(query, other)| [query, other].map(|query| format!("{with} {query}"))).collect();
    compare_in("functions-of-lists", 2, without_each, &queries.iter().map(|[query, other]| (&query[..], &other[..])).collect::<Vec<_>>());
}

/// A cast that isn't possible only matters where its result is needed, whichever way the subquery runs. DuckDB fails in most of these, and PostgreSQL returns the same for the first one.
#[test]
fn values_of_a_list_that_nobody_needs() {
    for without in [vec![], vec![Optimization::ListFunctions]] {
        let mut engine = make_engine(Options { optimizer: OptimizerOptions { without: without.into_iter().collect(), ..Default::default() }, ..Default::default() });
        engine.add("t", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&[1]))]));
        for (value, expected) in [
            ("(SELECT v::INTEGER FROM unnest(t.l) AS u(v) LIMIT 1)", "5"),
            ("(SELECT v::INTEGER FROM unnest(t.l) WITH ORDINALITY AS u(v, i) ORDER BY i DESC LIMIT 1)", "7"),
            ("(SELECT v::INTEGER FROM unnest(t.l) WITH ORDINALITY AS u(v, i) WHERE i = 3)", "7"),
            ("(SELECT max(v::INTEGER) FROM unnest(t.l) AS u(v) WHERE v <> 'no')", "7"),
            ("ARRAY(SELECT v::INTEGER FROM unnest(t.l) AS u(v) WHERE v::INTEGER > 5 AND v <> 'no')", "[7]"),
            ("(SELECT count(v::INTEGER) FROM unnest(t.l) AS u(v))", "3"),
            ("EXISTS (SELECT v::INTEGER FROM unnest(t.l) AS u(v))", "true"),
            // There's no such row, and that isn't the same as one with a null.
            ("(SELECT coalesce(v, 'none') FROM unnest(t.l) AS u(v) LIMIT 1 OFFSET 5)", "NULL"),
            ("(SELECT coalesce(v, 'none') FROM unnest(t.l) AS u(v) WHERE v = 'x')", "NULL"),
        ] {
            let sql = format!("SELECT {value} FROM (SELECT CASE WHEN n > 0 THEN ['5', 'no', '7'] END AS l FROM t) AS t");
            assert_eq!(crate::conveniences::rows(&engine, &sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1, [expected], "{sql}");
        }
    }
}

/// A join can't do that, because the subquery in `FROM` would need the outer rows first.
#[test]
fn a_list_from_another_subquery() {
    let mut engine = make_engine(Options::default());
    engine.add("t", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&[1, 2, 3]))]));
    let sql = "SELECT n, (SELECT sum(v) FROM unnest(ARRAY(SELECT w * 2 FROM unnest(t.l) AS m(w) WHERE w > 1)) AS u(v) WHERE v < 20) FROM (SELECT n, [n, 5, 12] AS l FROM t) AS t ORDER BY n";
    assert_eq!(crate::conveniences::rows(&engine, sql).unwrap().1, ["1 10", "2 14", "3 16"]);
}

/// A value has to be the only one, also if the first one is null.
#[test]
fn several_values_of_a_list() {
    for options in [OptimizerOptions::default(), OptimizerOptions { without: [Optimization::ListFunctions].into(), ..Default::default() }] {
        let mut engine = make_engine(Options { optimizer: options, ..Default::default() });
        engine.add("t", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&[1, 2, 3]))]));
        for list in ["[n, 1]", "[NULL, n]", "[NULL, NULL, n]"] {
            let sql = format!("SELECT (SELECT v FROM unnest(t.l) AS u(v) WHERE v IS NULL OR v > 0) FROM (SELECT {list} AS l FROM t) AS t");
            let error = query_in_time(&engine, &sql, 60).expect_err("there are several");
            assert!(error.to_string().contains("more than one row"), "{sql}: {error}");
        }
    }
}

/// Neither memory nor time may go with the square of a length: 80 GB for these lists, and 68 GB for the text.
#[test]
fn long_lists_of_the_outer_query() {
    const VALUES: i64 = 100_000;
    let mut engine = make_engine(Options { threads: 2, query_memory: 100 << 20, ..Default::default() });
    engine.add("numbers", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&(0..VALUES).collect::<Vec<_>>()))]));
    let words = "unnest(string_to_array(g.t, ' ')) AS u(v)";
    for (value, expected) in [
        ("SELECT count(DISTINCT v) FROM unnest(g.l) AS u(v)", VALUES),
        ("SELECT max(v) FROM unnest(g.l) AS u(v) WHERE v < g.k + 50", 49),
        ("SELECT (array_agg(v ORDER BY v DESC))[2] FROM unnest(g.l) AS u(v)", VALUES - 2),
        ("SELECT v FROM unnest(g.l) AS u(v) ORDER BY v DESC LIMIT 1 OFFSET 2", VALUES - 3),
        ("SELECT count(*) FROM (SELECT DISTINCT v % 1000 FROM unnest(g.l) AS u(v)) AS t", 1000),
        ("SELECT max(n) FROM (SELECT v % 1000, count(*) AS n FROM unnest(g.l) AS u(v) GROUP BY 1) AS t", VALUES / 1000),
        ("SELECT max(n) FROM (SELECT row_number() OVER (ORDER BY v) AS n FROM unnest(g.l) AS u(v)) AS t", VALUES),
        ("SELECT count(*) FROM (SELECT v FROM unnest(g.l) AS u(v) UNION SELECT v + 1 FROM unnest(g.l) AS u(v)) AS t", VALUES + 1),
        ("SELECT max(v - (SELECT min(w) FROM unnest(g.l) AS m(w))) FROM unnest(g.l) AS u(v)", VALUES - 1),
        ("SELECT max(n) FROM (SELECT v % 10, count(*) + (SELECT min(w) FROM unnest(g.l) AS m(w)) AS n FROM unnest(g.l) AS u(v) GROUP BY 1) AS t", VALUES / 10),
        ("SELECT count(*) FROM unnest(g.l) AS u(v) JOIN numbers ON n = v WHERE n % 2 = g.k", VALUES / 2),
        ("CASE WHEN EXISTS (SELECT * FROM unnest(g.l) AS u(v) WHERE v >= g.k) THEN 1 END", 1),
        ("CASE WHEN 7 IN (SELECT v FROM unnest(g.l) AS u(v)) THEN 1 END", 1),
        ("CASE WHEN EXISTS (SELECT * FROM unnest(g.l) AS u(v) JOIN numbers ON n = v) THEN 1 END", 1),
        (&format!("SELECT count(DISTINCT v) FROM {words}"), VALUES),
        (&format!("SELECT length(string_agg(v, ' ' ORDER BY v)) - length(g.t) FROM {words}"), 0),
    ] {
        let sql = format!("SELECT ({value}) FROM (SELECT n // {VALUES} AS k, array_agg(n) AS l, string_agg(n, ' ') AS t FROM numbers GROUP BY k) AS g");
        let ours = query_in_time(&engine, &sql, 60).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(cells(&ours), [[Some(Cell::Number(expected as i128))]], "{sql}");
    }
}

/// Everything that DuckDB can do with subqueries, apart from arrays, which we don't have yet, and window functions and `WITH RECURSIVE`, which have
/// tests of their own: what connects them with the query around them, what they are used as, what's in them, and where they are.
#[test]
fn all_kinds() {
    compare_fixed("kinds", &[
        // Connected by
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k = a.k) FROM a",
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k < a.k) FROM a",
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k <> a.k) FROM a",
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k = a.k OR b.m = a.m) FROM a",
        "SELECT id, (SELECT sum(b.x + a.x) FROM b WHERE b.k = a.k) FROM a",
        "SELECT id, (SELECT max(n) FROM (SELECT count(*) AS n FROM b WHERE b.k = a.k GROUP BY b.x + a.x) AS t) FROM a",
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k = a.k AND EXISTS (SELECT * FROM c WHERE c.k = b.k AND c.x < a.x)) FROM a",
        "SELECT id, (SELECT sum(x) FROM b WHERE b.m IN (SELECT m FROM c WHERE c.k = a.k)) FROM a",
        // Used as
        "SELECT id, (SELECT x FROM b WHERE b.id = a.k) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k AND b.x > a.x)",
        "SELECT id FROM a WHERE NOT EXISTS (SELECT * FROM b WHERE b.k = a.k AND b.x > a.x)",
        "SELECT id FROM a WHERE x IN (SELECT x FROM b WHERE b.k = a.k)",
        "SELECT id FROM a WHERE x NOT IN (SELECT x FROM b WHERE b.k = a.k)",
        "SELECT id FROM a WHERE (k, m) IN (SELECT k, m FROM b)",
        "SELECT id, x > ALL (SELECT x FROM b WHERE b.k = a.k) FROM a",
        "SELECT id, x <= ANY (SELECT x FROM b WHERE b.k = a.k) FROM a",
        "SELECT id, t.n FROM a, LATERAL (SELECT max(x) AS n FROM b WHERE b.k = a.k) AS t",
        "SELECT a.id, t.id FROM a LEFT JOIN LATERAL (SELECT id FROM b WHERE b.k = a.k AND b.x > a.x) AS t ON true",
        // With
        "SELECT id, (SELECT count(*) FROM (SELECT DISTINCT x FROM b WHERE b.k = a.k) AS t) FROM a",
        "SELECT id FROM a WHERE x IN (SELECT max(x) FROM b WHERE b.k = a.k GROUP BY m)",
        "SELECT id, (SELECT x FROM b WHERE b.k = a.k ORDER BY x DESC, id LIMIT 1) FROM a",
        "SELECT id, (SELECT x FROM b WHERE b.k = a.k ORDER BY x, id LIMIT 1 OFFSET 1) FROM a",
        "SELECT id, (WITH t AS (SELECT x FROM b WHERE b.k = a.k) SELECT sum(x) FROM t) FROM a",
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k = a.k HAVING count(*) > 1) FROM a",
        // A condition without columns, which mustn't be checked before grouping.
        "SELECT n FROM (SELECT count(*) AS n FROM a) AS t WHERE (SELECT count(*) FROM b) < 0",
        "SELECT id, (SELECT count(c.id) FROM b LEFT JOIN c ON c.k = b.k AND c.x > a.x WHERE b.k = a.k) FROM a",
        // In
        "SELECT id FROM a WHERE x > (SELECT avg(x) FROM b WHERE b.k = a.k)",
        "SELECT (SELECT max(x) FROM b WHERE b.k = a.k) AS most, count(*) FROM a GROUP BY 1",
        "SELECT k, sum(x) FROM a GROUP BY k HAVING sum(x) > (SELECT max(x) FROM b WHERE b.k = a.k)",
        "SELECT id FROM a ORDER BY (SELECT max(x) FROM b WHERE b.k = a.k), id LIMIT 7",
        "SELECT id FROM a ORDER BY id LIMIT (SELECT count(*) % 5 FROM b)",
        "SELECT sum((SELECT max(x) FROM b WHERE b.k = a.k)) FROM a",
        "SELECT id, CASE WHEN x > 5 THEN (SELECT max(x) FROM b WHERE b.k = a.k) ELSE (SELECT min(x) FROM c WHERE c.k = a.k) END FROM a",
        "SELECT a.id, b.id FROM a JOIN b ON a.k = b.k AND b.x > (SELECT avg(x) FROM c WHERE c.k = a.k)",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON a.k = b.k AND b.x > (SELECT avg(x) FROM c WHERE c.k = a.k)",
        "SELECT a.id, b.id FROM a RIGHT JOIN b ON a.k = b.k AND b.x > (SELECT avg(x) FROM c WHERE c.k = b.k)",
        "SELECT a.id, b.id FROM a FULL JOIN b ON a.k = b.k AND b.x > (SELECT avg(x) FROM c WHERE c.k = b.k)",
        "SELECT id, coalesce((SELECT max(x) FROM b WHERE b.k = a.k), 0) + 1 FROM a WHERE NOT (x < (SELECT min(x) FROM c WHERE c.k = a.k))",
        "SELECT max(n) FROM (SELECT (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) AS t",
        // Several levels
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k = a.k AND b.x > (SELECT avg(x) FROM c WHERE c.k = b.k AND c.m > (SELECT min(m) FROM d WHERE d.k = a.k))) FROM a",
    ]);
}

/// That the rows of `w` are different is only known once there's a single one. Then `DISTINCT` goes away, and the filters before and after it come together. The
/// second one can fail, so it couldn't be checked any earlier.
#[test]
fn filters_that_come_together() {
    let w = "WITH w AS (SELECT k, x, id FROM a WHERE id < 1), v AS (SELECT w.k, w.x, b.m FROM w JOIN b ON b.id = w.id)";
    let queries = [
        "SELECT k FROM (SELECT DISTINCT k, x FROM w WHERE x < 100) AS d WHERE k * x = 1000003 UNION ALL SELECT max(x) FROM w",
        "SELECT k FROM (SELECT DISTINCT k, x FROM w WHERE x < 100) AS d WHERE k * x <> 1000003 UNION ALL SELECT max(x) FROM w",
        "SELECT k FROM (SELECT DISTINCT k, x FROM w WHERE x < 100) AS d WHERE k * x = 1000003 AND k < (SELECT max(x) + 1000 FROM w)",
        "SELECT d.k, c.id FROM (SELECT DISTINCT k, x FROM w WHERE x < 100) AS d JOIN c ON c.k = d.k WHERE d.k * d.x = 1000003 OR (SELECT max(x) FROM w) IS NULL",
        // The same after a join.
        "SELECT k FROM (SELECT DISTINCT k, m FROM v WHERE m < 100) AS d WHERE k * m = 1000003 UNION ALL SELECT max(m) FROM v",
        "SELECT count(*) FROM (SELECT DISTINCT k, m FROM v WHERE m < 100) AS d WHERE k * m <> 1000003 AND k < (SELECT max(m) + 1000 FROM v)",
    ];
    let mut queries: Vec<String> = queries.iter().map(|query| format!("{w} {query}")).collect();
    // If nobody needs them, window functions go away between two filters as well, or between a join and a filter.
    let windows = "SELECT k, x, id, row_number() OVER (ORDER BY id) AS n FROM a WHERE x > 5";
    let joined = "SELECT a.k, a.x, b.id, rank() OVER (ORDER BY b.id) AS n FROM a JOIN b ON a.k = b.k WHERE a.x > 5";
    let around = [
        "SELECT k FROM (INNER) AS q WHERE k = 2 UNION ALL SELECT max(k) FROM c",
        "SELECT x FROM (INNER) AS q WHERE x + k < 20 UNION ALL SELECT k FROM (INNER) AS q WHERE n < 4 AND k > 3",
        "SELECT c.id, q.x FROM (INNER) AS q JOIN c ON c.k = q.k WHERE q.id < 9",
        "SELECT k, count(*) FROM (INNER) AS q WHERE id < 9 GROUP BY k",
    ];
    queries.extend([windows, joined].iter().flat_map(|inner| around.iter().map(move |around| around.replace("INNER", inner))));
    compare_fixed("filters-together", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

#[test]
fn values_in_all_places() {
    compare_fixed("values", &[
        "SELECT x, (SELECT max(y) FROM b) FROM a",
        "SELECT x FROM a WHERE x > (SELECT avg(x) FROM b)",
        "SELECT x FROM a WHERE money > (SELECT avg(money) FROM b) AND day <= (SELECT max(day) FROM c) AND s <> (SELECT min(s) FROM d)",
        "SELECT x + (SELECT min(k) FROM b) AS z, count(*) FROM a GROUP BY z",
        "SELECT k, sum(x) FROM a GROUP BY k HAVING sum(x) > (SELECT avg(x) FROM b)",
        "SELECT k, sum(x) + (SELECT count(*) FROM b) FROM a GROUP BY k",
        "SELECT sum(x * (SELECT count(*) FROM b)) FROM a",
        "SELECT id FROM a ORDER BY x * (SELECT 1), id LIMIT 3",
        "SELECT id FROM a ORDER BY id LIMIT (SELECT count(*) // 2 FROM b) OFFSET (SELECT 1)",
        "SELECT CASE WHEN x > (SELECT min(x) FROM b) THEN (SELECT 'large') ELSE (SELECT max(s) FROM c) END FROM a",
        "SELECT a.x, b.x FROM a JOIN b ON a.k = b.k AND a.x < (SELECT max(x) FROM c)",
        "SELECT x IN ((SELECT max(x) FROM b), 5, (SELECT min(x) FROM c)) FROM a",
        "SELECT x BETWEEN (SELECT min(x) FROM b) AND (SELECT avg(x) FROM b) FROM a",
        "SELECT (SELECT x FROM a WHERE false), (SELECT x FROM a WHERE false) IS NULL, coalesce((SELECT s FROM a WHERE false), 'none')",
        "SELECT x FROM a WHERE x > (SELECT x FROM b WHERE false) OR k = 1",
        "SELECT x FROM a WHERE NOT x > (SELECT x FROM b WHERE false)",
        "SELECT (SELECT (SELECT (SELECT max(x) FROM a) + 1 FROM b LIMIT 1) + 1), (SELECT count(*) FROM (SELECT 1 FROM a WHERE x > (SELECT 3)))",
        "SELECT DISTINCT (SELECT max(k) FROM b), k FROM a",
        "SELECT count(DISTINCT x + (SELECT max(k) FROM b)) FROM a",
        "SELECT x FROM a WHERE EXISTS (SELECT * FROM b WHERE x > 5)",
        "SELECT x FROM a WHERE NOT EXISTS (SELECT k FROM b GROUP BY k HAVING count(*) > 100)",
        "SELECT EXISTS (SELECT * FROM b LIMIT 0), EXISTS (SELECT count(*) FROM b WHERE false), EXISTS (SELECT x FROM b ORDER BY x OFFSET 3)",
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM b WHERE k = 100) THEN 1 ELSE 0 END, count(*) FROM a",
        // Whether `id` is `IN` something is never null, also not in a table that only has to have a match, or one that runs on its own.
        "SELECT count(DISTINCT a.k) FROM a JOIN (SELECT CASE WHEN id IN (SELECT id FROM c) THEN x + x ELSE x END AS n FROM b) AS t ON a.k = t.n",
        "SELECT DISTINCT a.k FROM a JOIN (SELECT CASE WHEN id IN (SELECT id FROM c) THEN x + 5 ELSE x END AS n FROM b) AS t ON a.k < t.n",
        "SELECT a.id, u.n FROM a, LATERAL (SELECT a.y AS n FROM (SELECT CASE WHEN concat(s, s) <= s THEN id ELSE 13 END AS n FROM b) AS t JOIN d ON t.n = d.k WHERE t.n NOT IN (SELECT 1 FROM c) GROUP BY d.s) AS u",
        // Lists that are only made of aggregates once there are groups.
        "SELECT x FROM a GROUP BY x HAVING ARRAY[2, 3] < ARRAY[sum(x), 1]",
    ]);
}

/// Each of the three tables has just what makes a difference, which random ones rarely have at the same time: if the inner `NOT IN` leaves
/// nothing because of a null, the outer one is true for all rows, also for null.
#[test]
fn nested_not_in() {
    let numbers = |values: &[Option<i64>]| MemoryColumn::nullable(Type::Int32, values);
    let mut engine = engine();
    engine.add("a", MemoryTable::new(vec![("x".into(), numbers(&[Some(1), None, Some(5)]))]));
    engine.add("b", MemoryTable::new(vec![("x".into(), numbers(&[Some(7), Some(2)]))]));
    engine.add("with_null", MemoryTable::new(vec![("y".into(), numbers(&[Some(2), None]))]));
    engine.add("without", MemoryTable::new(vec![("y".into(), numbers(&[Some(2), Some(3)]))]));
    let run = |table: &str, not: &str| {
        let sql = format!("SELECT count(*) FROM a WHERE x {not} IN (SELECT 5 FROM b WHERE b.x NOT IN (SELECT y FROM {table}))");
        rows(&engine.query(&sql).unwrap())[0][0].unwrap()
    };
    assert_eq!([run("with_null", "NOT"), run("with_null", "")], [3, 0]);
    // 7 is left, so there's a 5 to compare with.
    assert_eq!([run("without", "NOT"), run("without", "")], [1, 1]);
}

/// DuckDB doesn't support these.
#[test]
fn only_we_can() {
    compare_rewritten("only we can", &[
        (
            "SELECT id FROM a WHERE (k, m) NOT IN (SELECT k, m FROM b WHERE b.s = a.s)",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT * FROM b WHERE b.s = a.s AND (b.k = a.k AND b.m = a.m) IS NOT FALSE)",
        ),
        (
            "SELECT id, (k, m) IN (SELECT k, m FROM b WHERE b.x > a.x) FROM a",
            "SELECT id, (SELECT CASE WHEN bool_or(b.k = a.k AND b.m = a.m) THEN true WHEN bool_or((b.k = a.k AND b.m = a.m) IS NULL) THEN NULL ELSE false END FROM b WHERE b.x > a.x) FROM a",
        ),
    ]);
}

/// Several subqueries and tables that all have the same key. Only some of them say which rows of the others are needed.
#[test]
fn with_the_same_key() {
    let value = "(SELECT count(*) FROM b WHERE b.k = a.k)";
    let others = ["EXISTS (SELECT * FROM c WHERE c.k = a.k)", "NOT EXISTS (SELECT * FROM c WHERE c.k = a.k)", "a.k IN (SELECT k FROM c)", "(SELECT count(*) FROM c WHERE c.k = a.k) > 1"];
    let mut queries = vec![];
    for other in others {
        queries.push(format!("SELECT id, {value}, {other} FROM a"));
        queries.push(format!("SELECT id, {value} FROM a WHERE {other}"));
        queries.push(format!("SELECT id, {value} FROM a WHERE {other} OR x > 5"));
        queries.push(format!("SELECT id FROM a WHERE x > {value} AND {other}"));
    }
    // Here, the key of one is a constant, so that nothing is needed of its rows but their number.
    queries.push("SELECT id FROM a WHERE k NOT IN (SELECT 5 FROM b WHERE 22 NOT IN (SELECT DISTINCT 21 + id FROM c))".into());
    for join in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
        queries.push(format!("SELECT a.id, d.id, {value} FROM a {join} d ON a.k = d.k"));
        queries.push(format!("SELECT a.id, d.id, {value} FROM a {join} d ON a.k = d.k AND d.x > 5 WHERE a.x > 0"));
        // The same table once with a condition, and once without.
        queries.push(format!("SELECT a.id, e.id, {value} FROM a {join} a AS e ON a.k = e.k WHERE a.x > 5"));
        queries.push(format!("SELECT a.id, s.n FROM a {join} (SELECT k, count(*) AS n FROM b GROUP BY k) AS s ON a.k = s.k AND a.x > 5"));
        queries.push(format!("SELECT a.id, d.id, s.n FROM a {join} (SELECT k, count(*) AS n FROM b GROUP BY k) AS s ON a.k = s.k LEFT JOIN d ON d.k = a.k AND d.x > 5"));
    }
    compare_fixed("the same key", &queries.iter().map(String::as_str).collect::<Vec<_>>());
}

/// Aggregates in a subquery that are only about the query around it, or even one further out.
#[test]
fn aggregates_of_the_outer_query() {
    compare_fixed("outer aggregates", &[
        "SELECT (SELECT sum(a.x)) FROM a",
        "SELECT (SELECT sum(a.x) FROM b WHERE b.id = 0) FROM a",
        "SELECT (SELECT sum(a.x) + count(*) FROM b) FROM a",
        "SELECT (SELECT max(b.x + 1) + max(a.x) FROM b) FROM a",
        "SELECT id, (SELECT sum(a.x + b.x) FROM b) FROM a",
        "SELECT k, (SELECT sum(a.x)), count(*) FROM a GROUP BY k",
        "SELECT k, (SELECT count(*) FROM b WHERE b.x < sum(a.x)) FROM a GROUP BY k",
        "SELECT k, (SELECT sum(a.x) + max(b.x) FROM b WHERE b.k = a.k) FROM a GROUP BY k",
        "SELECT k, (SELECT count(*) FROM b WHERE b.k = a.k HAVING count(*) < max(a.x)) FROM a GROUP BY k",
        "SELECT k, (SELECT sum(b.x) FROM b WHERE b.k = max(a.m)) FROM a GROUP BY k",
        "SELECT k FROM a GROUP BY k HAVING EXISTS (SELECT * FROM b WHERE b.x > avg(a.x))",
        "SELECT k FROM a GROUP BY k HAVING count(*) IN (SELECT b.m + min(a.m) FROM b)",
        "SELECT k FROM a GROUP BY k ORDER BY (SELECT sum(a.x)) NULLS LAST, k LIMIT 3",
        "SELECT k, (SELECT x FROM b WHERE b.k < count(a.x) ORDER BY x DESC NULLS LAST, id LIMIT 1) FROM a GROUP BY k",
        // With a subquery in it, which is also about the outer query, or not.
        "SELECT id, (SELECT max(CASE WHEN a.x NOT IN (SELECT c.x FROM c WHERE c.k = b.k) THEN 1 ELSE 0 END) FROM b) FROM a",
        "SELECT id, (SELECT max((SELECT count(*) FROM c WHERE c.k = a.k)) FROM b) FROM a",
        "SELECT (SELECT max(a.x + (SELECT count(*) FROM c WHERE c.k = a.k)) FROM b WHERE b.id = 0) FROM a",
        "SELECT (SELECT max(a.x + (SELECT count(*) FROM c)) FROM b WHERE b.id = 0) FROM a",
        // Two levels further out, and one in between.
        "SELECT (SELECT (SELECT max(a.x) FROM c WHERE c.id = 0) FROM b WHERE b.id = 0) FROM a",
        "SELECT k, (SELECT max((SELECT count(*) FROM c WHERE c.x < b.x AND c.m < max(a.m))) FROM b) FROM a GROUP BY k",
        "SELECT k, (SELECT (SELECT count(*) + max(b.x) FROM c WHERE c.k = a.k) FROM b) FROM a GROUP BY k",
        "SELECT k, (SELECT max(t.y) FROM (SELECT b.x + sum(a.x) AS y FROM b) AS t) FROM a GROUP BY k",
        "SELECT k, (SELECT count(*) FROM (SELECT DISTINCT b.m FROM b WHERE b.x < max(a.x)) AS t) FROM a GROUP BY k",
        "SELECT sum(n) FROM (SELECT (SELECT max(a.x) + count(*) FROM b) AS n FROM a GROUP BY k) AS t",
        "SELECT k, (SELECT max(n) FROM (SELECT max(b.x) + max(a.x) AS n FROM b) AS t) FROM a GROUP BY k",
        // Together with other names from outside, in all places.
        "SELECT k, (SELECT count(*) FROM b, LATERAL (SELECT c.id FROM c WHERE c.k = b.k AND c.x > a.k) AS t WHERE b.m = min(a.m)) FROM a GROUP BY k",
        "SELECT k, (SELECT count(t.id) FROM b LEFT JOIN LATERAL (SELECT c.id FROM c WHERE c.k = b.k AND c.x > a.k) AS t ON true WHERE b.m = min(a.m)) FROM a GROUP BY k",
        "SELECT k, (SELECT count(*) FROM b LEFT JOIN c ON b.m = c.m AND c.x > a.k AND EXISTS (SELECT * FROM d WHERE d.k = b.k AND d.x > a.k) WHERE b.x < max(a.x)) FROM a GROUP BY k",
        "SELECT k FROM a GROUP BY k HAVING (SELECT count(*) FROM (SELECT b.x FROM b WHERE b.x > a.k AND b.x < sum(a.x)) AS t) > min(a.m)",
    ]);
    let mut engine = engine();
    engine.add("a", table(&random_tables(&mut Random(1))[0]));
    let error = |sql: &str| engine.query(sql).map(|_| ()).unwrap_err().to_string();
    // The marks for these don't show up anywhere.
    assert_eq!(error("SELECT id FROM a WHERE x > (SELECT max(a.x))"), "not supported: `max(a.x)` here");
    assert_eq!(engine.query("SELECT (SELECT max(a.x)) FROM a").unwrap().names, ["(SELECT max(a.x))"]);
}

/// A `FULL JOIN` in a subquery that uses the query around it, and joins within brackets.
#[test]
fn outer_joins_of_dependent_rows() {
    let mut queries = vec![];
    for join in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
        queries.extend([
            format!("SELECT id, (SELECT count(*) FROM b {join} c ON b.m = c.m AND c.k = a.k) FROM a"),
            format!("SELECT id, (SELECT count(b.id) * 1000 + count(c.id) FROM b {join} c ON b.m = c.m AND b.k = a.k) FROM a"),
            format!("SELECT id, (SELECT sum(b.x) FROM b {join} c ON b.m = c.m AND b.k = a.k AND c.x > a.x WHERE c.id IS NULL OR c.k = a.k) FROM a"),
            format!("SELECT id, (SELECT count(*) FROM b {join} c ON b.m = c.m WHERE coalesce(b.k, c.k) = a.k) FROM a"),
            format!("SELECT id, (SELECT count(c.id) FROM d LEFT JOIN (b {join} c ON b.m = c.m AND c.k = a.k) ON d.id = b.id) FROM a"),
            format!("SELECT id, (SELECT count(c.id) + count(*) FROM d, b {join} c ON b.m = c.m AND c.k = a.k WHERE d.id = b.id) FROM a"),
            format!("SELECT id, (SELECT count(t.n) FROM b {join} (SELECT m, count(*) AS n FROM c WHERE c.k = a.k GROUP BY m) AS t ON b.m = t.m) FROM a"),
        ]);
    }
    compare_fixed("outer joins", &queries.iter().map(String::as_str).collect::<Vec<_>>());
}

/// `n.x` is about a field of a column with JSON, which can be one of the outer query.
#[test]
fn fields_of_outer_columns() {
    let table = r#"(SELECT id, x, ('{"k": ' || coalesce(k, 0) || '}')::JSON AS n FROM a) AS t"#;
    let queries = [
        "SELECT id, (SELECT count(*) FROM b WHERE b.k = CAST(t.n->>'k' AS INT)) FROM",
        "SELECT id, (SELECT sum(b.x) FROM b WHERE b.k > CAST(n->>'k' AS INT) AND b.x < t.x) FROM",
        "SELECT id, EXISTS (SELECT * FROM b WHERE b.k = CAST(CAST(t.n.k AS TEXT) AS INT)) FROM",
        "SELECT id, (SELECT max(b.x) FROM b WHERE CAST(b.k AS TEXT) = CAST(n.k AS TEXT)) FROM",
        // Aggregates of the outer query, or not.
        "SELECT (SELECT max(t.n->>'k') || b.s FROM b WHERE b.id = 0) FROM",
        "SELECT (SELECT max(CAST(n.k AS TEXT)) || b.s FROM b WHERE b.id = 0) FROM",
        "SELECT (SELECT count(*) FROM b WHERE CAST(b.k AS TEXT) <= max(CAST(t.n.k AS TEXT))) FROM",
        "SELECT (SELECT max(CAST(n.k AS TEXT) || b.s) FROM b WHERE b.id < 3), id FROM",
    ];
    let mut all: Vec<String> = queries.iter().map(|query| format!("{query} {table}")).collect();
    all.extend([
        format!("SELECT id, (SELECT max(CAST(n.k AS TEXT)) FROM {table}) FROM b"),
        format!("SELECT id, (SELECT max(n->>'k') FROM {table} WHERE t.x > b.x) FROM b"),
        format!("SELECT k, (SELECT max(n->>'k') FROM {table} WHERE t.x > max(b.x)) FROM b GROUP BY k"),
    ]);
    compare_fixed("fields", &all.iter().map(String::as_str).collect::<Vec<_>>());
}

/// Values on the left side of `IN` that are from another query, and constants that are keys.
#[test]
fn values_from_elsewhere() {
    compare_fixed("elsewhere", &[
        "SELECT id, EXISTS (SELECT * FROM b WHERE b.m = a.k AND a.k IN (SELECT x FROM c WHERE c.m = b.k)) FROM a",
        "SELECT id FROM a WHERE s NOT IN (SELECT s FROM b WHERE b.m = a.k AND a.x IN (SELECT x FROM c WHERE c.m = b.k))",
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k AND a.x < ALL (SELECT x FROM c WHERE c.m = b.m))",
        "SELECT id, (SELECT a.x), (SELECT a.x + 1 WHERE a.x > 3), (SELECT 5 WHERE a.x > 3) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT 1 WHERE a.x > 3) OR a.k IN (SELECT a.m WHERE a.x < 2)",
        "SELECT id, (SELECT a.x WHERE 5 IN (SELECT k FROM b)), (SELECT a.x + (SELECT max(x) FROM b) WHERE a.m IN (SELECT m FROM c)) FROM a",
        "SELECT id, (SELECT a.x WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k)), (SELECT (SELECT a.x + a.m)) FROM a",
        "SELECT id, 22 NOT IN (SELECT 5 FROM c WHERE c.x > a.x), 5 IN (SELECT 5 FROM c WHERE c.k = a.k) FROM a",
        "SELECT n + 3, count(n) FROM (SELECT 5 AS n, x FROM a) AS t GROUP BY n + 3",
        "SELECT n + 3, count(n) FROM (SELECT (SELECT min(y) FROM b) AS n, x FROM a) AS t GROUP BY n + 3",
    ]);
}

/// Subqueries in `FROM` that use the tables before them, with the word for that or without.
#[test]
fn tables_that_use_the_ones_before() {
    let subqueries = [
        "SELECT * FROM b WHERE b.k = a.k",
        "SELECT b.id, b.x + a.x AS x FROM b WHERE b.k = a.k AND b.x > a.x",
        "SELECT max(x) AS x, count(*) AS id FROM b WHERE b.k = a.k",
        "SELECT x, count(*) AS id FROM b WHERE b.k = a.k GROUP BY x",
        "SELECT DISTINCT x, a.m AS id FROM b WHERE b.k = a.k",
        "SELECT x, id FROM b WHERE b.k = a.k ORDER BY x DESC NULLS LAST, id LIMIT 2",
        // Here, it matters that `s.x > 3` comes after the limit.
        "SELECT x, id FROM b WHERE b.k = a.k ORDER BY x, id LIMIT 2",
        "SELECT a.x + 1 AS x, a.id + 2 AS id",
        "SELECT b.id, c.x FROM b LEFT JOIN c ON b.m = c.m WHERE b.k = a.k",
        "SELECT id, x FROM b WHERE b.k = a.k AND EXISTS (SELECT * FROM c WHERE c.m = b.m AND c.k = a.k)",
        "SELECT id, x FROM (SELECT * FROM b WHERE b.k = a.k) AS t WHERE x > a.x",
        // All sides of these run for the same outer values.
        "SELECT x, id FROM b WHERE b.k = a.k UNION ALL SELECT x, id FROM c WHERE c.m = a.m AND c.x > a.x",
        "SELECT x, id FROM b WHERE b.k = a.k EXCEPT SELECT x, id FROM c WHERE c.k = a.k",
        "SELECT x, id FROM b WHERE b.k = a.k AND b.x > 5 UNION SELECT a.x, a.id",
        "(SELECT x, id FROM b WHERE b.k = a.k ORDER BY x, id LIMIT 1) UNION ALL SELECT max(x), count(*) FROM c WHERE c.k = a.k",
    ];
    let mut queries = vec![];
    for of in subqueries {
        queries.extend([
            format!("SELECT a.id, s.x, s.id FROM a, LATERAL ({of}) AS s"),
            format!("SELECT a.id, s.x, s.id FROM a, ({of}) AS s WHERE s.x > 3"),
            format!("SELECT a.id, s.x, s.id FROM a CROSS JOIN LATERAL ({of}) AS s"),
            format!("SELECT a.id, s.x, s.id FROM a JOIN LATERAL ({of}) AS s ON s.x < a.x"),
            format!("SELECT a.id, s.x, s.id FROM a LEFT JOIN LATERAL ({of}) AS s ON true"),
            format!("SELECT a.id, s.x, s.id FROM a LEFT JOIN ({of}) AS s ON s.x > 3 WHERE a.x > 0"),
            // The condition of the join only decides about matches, also if it's about the left side.
            format!("SELECT a.id, s.x, s.id FROM a LEFT JOIN LATERAL ({of}) AS s ON a.x > 5 AND s.x > 1 WHERE a.m > 0"),
            // Conditions that can filter the rows before it, or have to wait for a join that adds rows without them.
            format!("SELECT a.id, d.id, s.x FROM a LEFT JOIN LATERAL ({of}) AS s ON true LEFT JOIN d ON d.k = s.x WHERE a.x > 0 AND a.m IS NOT NULL"),
            format!("SELECT a.id, d.id, s.x FROM a CROSS JOIN LATERAL ({of}) AS s RIGHT JOIN d ON d.id = a.id WHERE a.x IS NULL"),
            format!("SELECT a.id, d.id, s.x FROM a CROSS JOIN LATERAL ({of}) AS s FULL JOIN d ON d.id = a.id AND d.x > 5 WHERE a.x IS NULL OR a.k = 3"),
            format!("SELECT a.id, d.id, s.x FROM d LEFT JOIN (a CROSS JOIN LATERAL ({of}) AS s) ON d.id = a.id WHERE a.x IS NULL"),
            format!("SELECT a.id, d.id, s.x FROM d JOIN (a LEFT JOIN LATERAL ({of}) AS s ON s.x > a.x) ON d.id = a.id"),
            format!("SELECT a.id, d.id, e.id, s.x FROM d, e LEFT JOIN (a CROSS JOIN LATERAL ({of}) AS s) ON e.id = a.id WHERE d.id = e.id"),
            format!("SELECT a.id, d.id, s.x, s.id FROM d LEFT JOIN a ON a.id = d.k LEFT JOIN LATERAL ({of}) AS s ON true"),
            format!("SELECT a.id, d.id, s.x FROM a, LATERAL ({of}) AS s LEFT JOIN d ON d.k = s.x"),
            // DuckDB has an internal error if it doesn't need one of the columns.
            format!("SELECT id, (SELECT sum(s.x) + max(s.id) FROM c, LATERAL ({of}) AS s WHERE c.m = a.m) FROM a"),
        ]);
    }
    queries.extend([
        // Set operations next to it, and around it.
        "SELECT a.id, s.x, u.n FROM a, LATERAL (SELECT x FROM b WHERE b.k = a.k) AS s, (SELECT count(*) AS n FROM c UNION ALL SELECT sum(m) FROM d) AS u WHERE a.x > 5".into(),
        "SELECT a.id, u.n, s.x FROM a CROSS JOIN (SELECT k AS n FROM c UNION SELECT m FROM d) AS u LEFT JOIN LATERAL (SELECT x FROM b WHERE b.k = u.n AND b.x > a.x) AS s ON true WHERE a.m = u.n".into(),
        "SELECT a.id, s.x FROM a, LATERAL (SELECT x FROM b WHERE b.k = a.k ORDER BY x, id LIMIT 1) AS s WHERE a.x > 5 UNION ALL SELECT a.id, (SELECT max(x) FROM c WHERE c.k = a.k) FROM a".into(),
        "SELECT k, (SELECT max(n) FROM (SELECT count(*) AS n FROM b WHERE b.x < sum(a.x) UNION ALL SELECT max(a.m)) AS t) FROM a GROUP BY k".into(),
        "SELECT a.id, s.n, t.x FROM a, (SELECT max(b.x) AS n FROM b WHERE b.k = a.k) AS s, (SELECT min(c.x) AS x FROM c WHERE c.k = a.k AND c.x < s.n) AS t".into(),
        "SELECT a.id, t.x FROM a, LATERAL (SELECT b.x FROM b WHERE b.k = a.k AND b.x IN (SELECT max(x) FROM c WHERE c.k = b.k GROUP BY m)) AS t".into(),
        "SELECT a.id, t.n FROM a, LATERAL (SELECT b.x + a.x + (SELECT count(*) FROM c WHERE c.k = b.k AND c.x < b.x) AS n FROM b WHERE b.k = a.k) AS t".into(),
        "SELECT a.id, t.x FROM a, LATERAL (SELECT b.x, s.y FROM b, LATERAL (SELECT c.y FROM c WHERE c.k = b.k AND c.x < a.x) AS s WHERE b.m = a.m) AS t".into(),
        "SELECT a.id, t.n FROM a, (SELECT count(s.n) AS n FROM b, (SELECT (SELECT count(*) FROM d WHERE d.k = c.k AND d.x < a.x) AS n FROM c) AS s) AS t".into(),
        "SELECT a.id, (SELECT sum(s.n) FROM (SELECT (SELECT max(d.x) FROM d WHERE d.k = c.k AND d.x < a.x) AS n FROM c WHERE c.m = a.m) AS s) FROM a".into(),
        "SELECT a.id, t.n FROM a, LATERAL (SELECT s.n FROM (SELECT count(*) AS n FROM b WHERE b.k = a.k) AS s) AS t".into(),
        "SELECT a.id, s.x, t.y FROM a, LATERAL (SELECT a.x + 1 AS x) AS s, LATERAL (SELECT s.x * 2 AS y) AS t".into(),
        "SELECT a.k, sum(s.n) FROM a, LATERAL (SELECT count(*) AS n FROM b WHERE b.k = a.k) AS s GROUP BY a.k HAVING sum(s.n) > 2".into(),
        "SELECT a.id, s.id FROM a JOIN c ON a.k = c.k, LATERAL (SELECT id FROM b WHERE b.k = c.k AND b.m = a.m) AS s".into(),
        // The innermost one uses the table before it, and also the outermost query. In between, there's one that could be a part of the query around it.
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM b, LATERAL (SELECT c.x FROM c, LATERAL (SELECT max(d.x) AS x FROM d WHERE d.m = c.m AND d.x < a.x) AS u WHERE u.x > c.x) AS v WHERE v.x = b.x)".into(),
        "SELECT id, (SELECT count(*) FROM b, LATERAL (SELECT c.x FROM c, LATERAL (SELECT x FROM d WHERE d.m = c.m AND d.x < a.x ORDER BY x, id LIMIT 1) AS u) AS v WHERE v.x = b.x) FROM a".into(),
        "SELECT id, (SELECT count(*) FROM b, (SELECT c.x FROM c JOIN LATERAL (SELECT max(d.x) AS x FROM d WHERE d.m = c.m AND d.x < a.x) AS u ON u.x = c.k) AS v WHERE v.x = b.x) FROM a".into(),
    ]);
    compare_fixed("lateral", &queries.iter().map(String::as_str).collect::<Vec<_>>());
}

/// Subqueries in the condition of a join, which can be about one of its sides, or both.
#[test]
fn conditions_of_joins() {
    let conditions = [
        "EXISTS (SELECT * FROM c WHERE c.k = a.k)",
        "NOT EXISTS (SELECT * FROM c WHERE c.k = b.k AND c.x > 5)",
        "b.x = (SELECT max(x) FROM c WHERE c.k = a.k)",
        "b.x < (SELECT max(x) FROM c WHERE c.k = b.k)",
        "a.x > (SELECT avg(x) FROM c WHERE c.k = b.k)",
        "(SELECT count(*) FROM c WHERE c.k = a.k) > (SELECT count(*) FROM d WHERE d.k = b.k)",
        "a.x > (SELECT min(x) FROM c)",
        "b.x IN (SELECT x FROM c)",
        "a.x NOT IN (SELECT x FROM c WHERE c.k = a.k AND x IS NOT NULL)",
        "(b.x > 5 OR EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.x > a.x))",
        "a.x > (SELECT x FROM c WHERE c.k = a.k ORDER BY x, id LIMIT 1)",
    ];
    let of_both = [
        "EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.x > b.x)",
        "a.x + b.x > (SELECT sum(c.x) FROM c WHERE c.k = a.k AND c.m = b.m)",
        "b.x IN (SELECT x FROM c WHERE c.k = a.k)",
        "(a.x IS NULL OR NOT EXISTS (SELECT * FROM c WHERE c.m = b.m AND c.x < a.x))",
        "b.x > (SELECT min(x) FROM c WHERE c.k = a.k) AND a.x < (SELECT count(*) FROM c WHERE c.k = a.k AND c.m = b.m)",
    ];
    let mut queries = vec![];
    for (join, conditions) in [("JOIN", [&conditions[..], &of_both].concat()), ("LEFT JOIN", [&conditions[..], &of_both].concat()), ("RIGHT JOIN", [&conditions[..], &of_both].concat()), ("FULL JOIN", [&conditions[..], &of_both].concat())] {
        for condition in conditions {
            queries.push(format!("SELECT a.id, b.id FROM a {join} b ON a.k = b.k AND {condition}"));
            queries.push(format!("SELECT a.id, b.id, d.id FROM a {join} b ON a.k = b.k AND {condition} LEFT JOIN d ON d.id = b.id"));
        }
    }
    for condition in of_both {
        queries.extend([
            format!("SELECT a.id, b.id FROM a LEFT JOIN b ON a.k = b.k AND {condition} WHERE a.x > 5 AND b.x IS NULL"),
            format!("SELECT a.id, b.id, d.id FROM a LEFT JOIN b ON a.k = b.k AND {condition} RIGHT JOIN d ON d.id = a.id WHERE a.x IS NULL"),
            format!("SELECT a.id, b.id, d.id FROM a JOIN b ON a.k = b.k AND {condition} JOIN d ON d.id = a.id WHERE a.x > 5 AND b.m > 1 AND d.m > a.m"),
            format!("SELECT a.id, b.id, d.id FROM d, a LEFT JOIN b ON a.k = b.k AND {condition} WHERE d.id = a.m"),
            format!("SELECT d.id, (SELECT count(b.id) + count(*) FROM a LEFT JOIN b ON a.k = b.k AND {condition} WHERE a.m = d.m) FROM d"),
            format!("SELECT d.id, (SELECT count(b.id) FROM a LEFT JOIN b ON a.k = b.k AND b.m = d.m AND {condition} WHERE a.id = d.id) FROM d"),
        ]);
    }
    // Names from outside in a join whose rows can be missing after another one. Rows of the last table stay for each row of the query around it.
    for join in ["RIGHT JOIN", "FULL JOIN"] {
        queries.extend([
            format!("SELECT id, (SELECT count(*) FROM d JOIN b ON d.k = b.k AND a.s IS NULL {join} c ON d.k = c.k) FROM a"),
            format!("SELECT id, (SELECT count(*) + count(b.x) FROM d LEFT JOIN b ON d.k = b.k AND b.x < a.x {join} c ON d.k = c.k) FROM a"),
            format!("SELECT id, (SELECT count(*) + count(d.x) FROM e, d JOIN b ON d.k = b.k AND d.x < a.x {join} c ON d.k = c.k WHERE e.id < 3) FROM a"),
            format!("SELECT id, (SELECT count(*) + count(t.k) FROM (SELECT k FROM d WHERE d.x > a.x) AS t {join} c ON c.k = t.k) FROM a"),
            format!("SELECT id, (SELECT count(*) FROM d JOIN b ON d.k = b.k AND a.x > 5 {join} c ON d.k = c.k AND c.x < a.x JOIN e ON e.id = c.id) FROM a"),
            format!("SELECT id FROM a WHERE NOT EXISTS (SELECT * FROM d SEMI JOIN b ON d.k = b.k AND a.x > 5 {join} c ON d.k = c.k WHERE c.x > 25)"),
            format!("SELECT id, (SELECT count(*) FROM d JOIN b ON d.k = b.k AND a.x > 5 {join} (SELECT c.k FROM c LEFT JOIN e ON c.m = e.m) AS t ON d.k = t.k) FROM a"),
            // Also in a subquery of the condition.
            format!("SELECT id, (SELECT count(*) FROM d JOIN b ON d.k = b.k AND EXISTS (SELECT * FROM e WHERE e.k = a.k) {join} c ON d.k = c.k) FROM a"),
            format!("SELECT id, (SELECT count(*) + count(b.x) FROM d LEFT JOIN b ON d.k = b.k AND b.x < (SELECT max(x) FROM e WHERE e.k = a.k AND e.m = d.m) {join} c ON d.k = c.k) FROM a"),
            format!("SELECT id, (SELECT count(*) FROM d {join} b ON d.k = b.k AND d.x > a.x JOIN e ON e.id = b.id {join} c ON e.k = c.k) FROM a"),
        ]);
    }
    compare_fixed("conditions of joins", &queries.iter().map(String::as_str).collect::<Vec<_>>());
}

/// The same in a subquery that depends on the query around it. Both sides of the join can need values from there, also within another subquery in `FROM`.
#[test]
fn conditions_of_joins_with_outer_values() {
    // The largest value for the rows of one side, and for rows of the query around it.
    let largest = |side: &str| format!("(SELECT max(c.x) FROM c WHERE c.x < a.x AND c.k = {side}.k)");
    let (of_b, of_d) = (largest("b"), largest("d"));
    let any = "EXISTS (SELECT x FROM e INTERSECT SELECT x FROM c WHERE c.x < a.x)";
    // DuckDB can't run most of these, so it gets another form of them.
    let joins = [
        (format!("b JOIN d ON b.k = d.k AND {any}"), None),
        (format!("b JOIN d ON b.k = d.k AND d.x < {of_d}"), None),
        (format!("b LEFT JOIN d ON b.k = d.k AND d.x < {of_d}"), Some(format!("b LEFT JOIN (SELECT * FROM d WHERE d.x < {of_d}) AS d ON b.k = d.k"))),
        (format!("b LEFT JOIN d ON b.k = d.k AND d.x < {of_b}"), Some(format!("(SELECT *, {of_b} AS largest FROM b) AS b LEFT JOIN d ON b.k = d.k AND d.x < b.largest"))),
        (format!("b LEFT JOIN d ON b.k = d.k AND {any}"), Some(format!("b LEFT JOIN (SELECT * FROM d WHERE {any}) AS d ON b.k = d.k"))),
        (format!("b RIGHT JOIN d ON b.k = d.k AND b.x < {of_b}"), Some(format!("(SELECT * FROM b WHERE b.x < {of_b}) AS b RIGHT JOIN d ON b.k = d.k"))),
        (format!("b RIGHT JOIN d ON b.k = d.k AND b.x < {of_d}"), Some(format!("b RIGHT JOIN (SELECT *, {of_d} AS largest FROM d) AS d ON b.k = d.k AND b.x < d.largest"))),
        (
            format!("b JOIN e ON b.id = e.id AND e.x < a.x LEFT JOIN d ON b.k = d.k AND d.x < {of_d}"),
            Some(format!("b JOIN e ON b.id = e.id AND e.x < a.x LEFT JOIN (SELECT * FROM d WHERE d.x < {of_d}) AS d ON b.k = d.k")),
        ),
        (
            format!("b LEFT JOIN (SELECT d.* FROM d JOIN e ON d.id = e.id AND e.x < a.x) AS d ON b.k = d.k AND d.x < {of_d}"),
            Some(format!("b LEFT JOIN (SELECT d.* FROM d JOIN e ON d.id = e.id AND e.x < a.x WHERE d.x < {of_d}) AS d ON b.k = d.k")),
        ),
        (format!("e, b JOIN d ON b.k = d.k AND d.x < {of_d} AND e.id < 3"), Some(format!("e JOIN b ON true JOIN d ON b.k = d.k AND d.x < {of_d} AND e.id < 3"))),
    ];
    let mut queries = vec![];
    for (join, other) in &joins {
        let other = other.as_ref().unwrap_or(join);
        for (start, end) in [
            ("SELECT id, (SELECT count(*) + count(b.id) + 100 * count(d.id) FROM ", ") FROM a"),
            ("SELECT id, (SELECT count(*) + count(t.i) + 100 * count(t.j) FROM (SELECT b.id, d.id FROM ", ") AS t (i, j)) FROM a"),
            ("SELECT id, (SELECT count(t.i) + 100 * count(t.j) FROM b AS s JOIN (SELECT b.id, d.id FROM ", ") AS t (i, j) ON t.i = s.id) FROM a"),
        ] {
            queries.push([join, other].map(|from| format!("{start}{from}{end}")));
        }
    }
    compare_rewritten("conditions with outer values", &queries.iter().map(|[query, other]| (query.as_str(), other.as_str())).collect::<Vec<_>>());
}

/// All that connects these with the query around them are equalities.
#[test]
fn connected_by_equalities() {
    compare_fixed("equalities", &[
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k)",
        "SELECT id FROM a WHERE NOT EXISTS (SELECT * FROM b WHERE b.k = a.k AND b.x > 5)",
        "SELECT id FROM a WHERE k IN (SELECT k FROM b)",
        "SELECT id, EXISTS (SELECT * FROM b WHERE b.k = a.k AND a.x < b.y), EXISTS (SELECT * FROM b WHERE b.k = a.k) FROM a",
        "SELECT id FROM a WHERE k NOT IN (SELECT k FROM b)",
        "SELECT id FROM a WHERE k NOT IN (SELECT k FROM b WHERE k IS NOT NULL)",
        // Only rows where nobody knows whether they are in the inner one.
        "SELECT id FROM a WHERE x NOT IN (SELECT y FROM b WHERE (b.k IN (SELECT m FROM c)) IS NULL)",
        "SELECT id FROM a WHERE k IN (SELECT m FROM b WHERE (b.x IN (SELECT y FROM c WHERE c.k IN (SELECT m FROM d))) IS NULL AND b.id % 3 > 0)",
        "SELECT id, x NOT IN (SELECT 5 FROM b WHERE b.x NOT IN (SELECT y FROM c)) FROM a",
        "SELECT id FROM e WHERE x NOT IN (SELECT 5 FROM b WHERE b.x NOT IN (SELECT y FROM e))",
        "SELECT id FROM a WHERE x NOT IN (SELECT 5 FROM b WHERE b.x NOT IN (SELECT y FROM c WHERE y NOT IN (SELECT m FROM d)))",
        "SELECT id FROM a WHERE (x, m) NOT IN (SELECT 5, m FROM b WHERE b.x IS NULL OR b.x NOT IN (SELECT y FROM c))",
        "SELECT id FROM a WHERE k NOT IN (SELECT k FROM b WHERE false)",
        "SELECT id FROM a WHERE k IN (SELECT m FROM b WHERE b.k = a.k)",
        // Only a single row because the others are the same.
        "SELECT id, (SELECT DISTINCT b.k FROM b WHERE b.k = a.k), (SELECT DISTINCT 5 FROM b WHERE b.k > a.k) FROM a",
        "SELECT id FROM a WHERE x NOT IN (SELECT x FROM b WHERE b.k = a.k)",
        "SELECT id, k IN (SELECT k FROM b), k NOT IN (SELECT m FROM b WHERE b.k = a.k), EXISTS (SELECT * FROM b WHERE b.k = a.k) FROM a",
        "SELECT id FROM a WHERE (k, m) IN (SELECT k, m FROM b)",
        "SELECT id FROM a WHERE x > 10 OR EXISTS (SELECT * FROM b WHERE b.k = a.k) OR k IN (SELECT m FROM c)",
        "SELECT id FROM a WHERE x > (SELECT avg(x) FROM b WHERE b.k = a.k)",
        "SELECT id, (SELECT max(x) FROM b WHERE b.k = a.k), (SELECT count(*) FROM b WHERE b.k = a.k), (SELECT count(x) + 1 FROM b WHERE b.k = a.k AND b.m = a.m) FROM a",
        "SELECT id, (SELECT a.x + sum(b.x) FROM b WHERE b.k = a.k), (SELECT coalesce(sum(x), a.id) FROM b WHERE b.k = a.k) FROM a",
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k = a.k HAVING count(*) > 2), (SELECT count(*) FROM b WHERE b.k = a.k HAVING sum(x) > a.x) FROM a",
        "SELECT id, (SELECT max(x) FROM b WHERE b.k = a.k + 1), (SELECT max(b.x) FROM b, c WHERE b.k = a.k AND b.m = c.m) FROM a",
        "SELECT id, (SELECT min(s) FROM b WHERE a.k = b.k), (SELECT max(day) FROM b WHERE b.s = a.s) FROM a",
        "SELECT id, (SELECT count(DISTINCT x) FROM b WHERE b.k = a.k) FROM a",
        "SELECT CASE WHEN (SELECT count(*) FROM b WHERE b.k = a.k) > 2 THEN 'many' WHEN EXISTS (SELECT * FROM c WHERE c.k = a.k) THEN 'few' ELSE 'none' END, count(*) FROM a GROUP BY 1",
        "SELECT sum((SELECT max(x) FROM b WHERE b.k = a.k)), max((SELECT s FROM c WHERE c.id = a.id)) FROM a",
        "SELECT (SELECT max(x) FROM b WHERE b.k = a.k) AS most, count(*) FROM a GROUP BY most",
        "SELECT id FROM a ORDER BY (SELECT max(x) FROM b WHERE b.k = a.k), id LIMIT 5",
        "SELECT k, (SELECT max(x) FROM b WHERE b.k = a.k) FROM a GROUP BY k",
        "SELECT k, sum(x) FROM a GROUP BY k HAVING sum(x) > (SELECT max(x) FROM b WHERE b.k = a.k)",
        "SELECT k, count(*) FROM a GROUP BY k HAVING EXISTS (SELECT * FROM b WHERE b.k = a.k) AND count(*) > 1 ORDER BY (SELECT count(*) FROM c WHERE c.m = a.k), k",
        "SELECT id, (SELECT x FROM b WHERE b.id = a.id), (SELECT coalesce(b.x, a.x) FROM b WHERE b.id = a.id), (SELECT 5 FROM b WHERE b.id = a.id) FROM a",
        "SELECT a.id, b.id FROM a JOIN b ON a.k = b.k WHERE a.x > (SELECT avg(x) FROM c WHERE c.k = a.k AND c.m = b.m)",
        "SELECT id FROM a WHERE k IN (SELECT k FROM b GROUP BY k HAVING count(*) > 2)",
        "SELECT id FROM a WHERE m IN (SELECT m FROM b WHERE b.k = a.k GROUP BY m HAVING sum(x) > 3)",
        "SELECT id FROM a WHERE x IN (SELECT max(x) FROM b WHERE b.k = a.k)",
        "SELECT id FROM a WHERE x IN (SELECT max(x) FROM b)",
        "SELECT id, EXISTS (SELECT count(*) FROM b WHERE b.k = a.k), EXISTS (SELECT count(*) FROM b WHERE b.k = a.k HAVING count(*) > 1) FROM a",
        "SELECT id FROM a WHERE k IN (SELECT DISTINCT k FROM b WHERE x IN (SELECT x FROM c WHERE c.m = b.m))",
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k AND b.x > (SELECT avg(x) FROM c WHERE c.k = b.k))",
        "SELECT id FROM (SELECT * FROM a WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k)) AS q WHERE x > (SELECT min(x) FROM c WHERE c.k = q.k)",
        "SELECT q.id, c.id FROM (SELECT id, k, (SELECT max(x) FROM b WHERE b.k = a.k) AS most FROM a) AS q JOIN c ON q.k = c.k WHERE most > c.x",
        // The side with something from outside can also be about the table in there.
        "SELECT id, (SELECT max(b.x) FROM b WHERE b.k = CASE WHEN EXISTS (SELECT * FROM c WHERE c.x < b.id) THEN a.k ELSE a.m END) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM b WHERE a.k + (SELECT count(*) FROM c WHERE c.k = b.m) = b.k)",
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k + (SELECT count(*) FROM c WHERE c.x > 9))",
    ]);
}

/// A subquery is all that connects two tables, so its different pairs become a table between them.
#[test]
fn between_two_tables() {
    compare_fixed("between", &[
        "SELECT a.id, b.id FROM a JOIN b ON b.k IN (SELECT c.k FROM c WHERE c.m = a.m)",
        "SELECT a.id, b.id FROM a, b WHERE b.k IN (SELECT c.k FROM c WHERE c.m = a.m) AND a.x > 5",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.id = b.id)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m AND c.x > 3) AND a.x > 5 AND b.y < 50",
        "SELECT count(*), sum(a.x), sum(b.y) FROM a, b WHERE EXISTS (SELECT * FROM c JOIN d ON c.k = d.k WHERE c.id = a.id AND d.id = b.id)",
        // Texts, and something that's calculated.
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.s = a.s AND c.day = b.day)",
        "SELECT a.id, b.id FROM a, b WHERE b.s || a.k IN (SELECT c.s || c.k FROM c)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k % 3 = a.k AND coalesce(c.m, 1) = b.m)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.k = b.m)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.k = b.m AND c.m = a.m AND c.m = b.k)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND 3 = b.m AND c.x > 3)",
        // More conditions about both.
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m AND c.x > b.x)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m AND c.x > b.x AND c.y < a.y)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m AND c.x IS NOT DISTINCT FROM b.x)",
        "SELECT a.id, b.id FROM a, b WHERE a.k = b.k AND EXISTS (SELECT * FROM c WHERE c.m = a.m AND c.id = b.id)",
        "SELECT a.id, b.id FROM a, b WHERE a.x < b.x AND EXISTS (SELECT * FROM c WHERE c.m = a.m AND c.id = b.id)",
        // With other tables.
        "SELECT a.id, b.id, d.id FROM a JOIN d ON a.id = d.id JOIN b ON b.k IN (SELECT c.k FROM c WHERE c.m = a.m) WHERE d.x > 5",
        "SELECT a.id, b.id, d.id FROM a, b, d WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m AND c.id = d.id)",
        "SELECT a.id, b.id, d.id FROM a, b, d WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.id = b.id) AND EXISTS (SELECT * FROM c WHERE c.m = b.m AND c.id = d.id)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.id = b.id) AND EXISTS (SELECT * FROM d WHERE d.k = a.k AND d.m = b.m)",
        "SELECT a.id, b.id, d.id FROM a JOIN b ON b.k IN (SELECT c.k FROM c WHERE c.m = a.m) LEFT JOIN d ON d.id = b.id",
        "SELECT a.id, b.id, d.id FROM a LEFT JOIN d ON d.id = a.id JOIN b ON b.k IN (SELECT c.k FROM c WHERE c.m = a.m AND c.x > 0)",
        "SELECT a.id, b.id, d.id FROM a LEFT JOIN d ON d.id = a.id JOIN b ON b.k IN (SELECT c.k FROM c WHERE c.m = d.m)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m AND EXISTS (SELECT * FROM d, e WHERE d.id = c.id AND e.k = d.k AND e.m = c.m))",
        // Outer joins, and what has to be false.
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k IN (SELECT c.k FROM c WHERE c.m = a.m AND c.x > 10)",
        "SELECT a.id, b.id FROM a, b WHERE NOT EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m)",
        "SELECT a.id, b.id FROM a, b WHERE a.k = b.k AND b.m NOT IN (SELECT c.m FROM c WHERE c.k = a.m)",
        "SELECT a.id, b.id, EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m) FROM a, b WHERE a.id < 10",
        "SELECT a.id, b.id FROM a, b WHERE a.id < 10 AND (b.x > 20 OR EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.m = b.m))",
        // How often a row comes may or may not matter.
        "SELECT DISTINCT a.k, b.m FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.id = b.id)",
        "SELECT a.k, max(b.x), count(*) FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.id = b.id) GROUP BY a.k",
        "SELECT id FROM e WHERE EXISTS (SELECT * FROM a, b WHERE a.k = e.k AND EXISTS (SELECT * FROM c WHERE c.m = a.m AND c.id = b.id))",
        "SELECT id, (SELECT count(*) FROM a, b WHERE a.k = e.k AND EXISTS (SELECT * FROM c WHERE c.m = a.m AND c.id = b.id)) FROM e",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.id = b.id) ORDER BY a.id, b.id LIMIT 7",
        // The subquery has groups or a limit.
        "SELECT a.id, b.id FROM a, b WHERE b.k IN (SELECT c.k FROM c WHERE c.m = a.m GROUP BY c.k HAVING count(*) > 1)",
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT c.x FROM c WHERE c.k = a.k AND c.m = b.m UNION ALL SELECT d.x FROM d WHERE d.k = b.k AND d.m = a.m)",
        // It only fails for rows that nothing needs.
        "SELECT a.id, b.id FROM a, b WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k AND c.id = b.id AND c.m = b.m AND (CASE WHEN c.x > 100 THEN 'no' ELSE '1' END)::INT = 1)",
    ]);
}

/// Only few rows are left of the first table, and they filter the next one, which filters the one after it.
#[test]
fn chains_of_outer_joins() {
    compare_fixed("chains", &[
        "SELECT t.id, b.id, c.id FROM (SELECT * FROM a ORDER BY id LIMIT 2) AS t LEFT JOIN b ON b.k = t.k LEFT JOIN c ON c.m = b.m",
        "SELECT t.id, b.id, c.id, d.id FROM (SELECT * FROM a ORDER BY id LIMIT 2) AS t LEFT JOIN b ON b.k = t.k AND b.x > 0 LEFT JOIN c ON c.m = b.m AND c.x < 20 LEFT JOIN d ON d.id = c.id",
        "SELECT t.id, b.id, c.id FROM (SELECT * FROM a ORDER BY id LIMIT 3) AS t LEFT JOIN b ON b.k = t.k LEFT JOIN c ON c.k = b.k AND c.k = t.k",
        "SELECT t.id, b.id, c.id FROM (SELECT * FROM a ORDER BY id LIMIT 3) AS t LEFT JOIN b ON b.k = t.k LEFT JOIN c ON c.k = t.k AND c.m = b.m",
        "SELECT t.id, b.id, g.n FROM (SELECT * FROM a ORDER BY id LIMIT 2) AS t LEFT JOIN b ON b.k = t.k LEFT JOIN (SELECT m, count(*) AS n FROM c GROUP BY m) AS g ON g.m = b.m",
        "SELECT t.id, b.id, EXISTS (SELECT * FROM c WHERE c.m = b.m AND c.s = b.s), (SELECT max(d.x) FROM d WHERE d.k = b.m) FROM (SELECT * FROM a ORDER BY id LIMIT 2) AS t LEFT JOIN b ON b.k = t.k",
        "SELECT t.id, b.id, c.id FROM (SELECT * FROM a ORDER BY id LIMIT 2) AS t LEFT JOIN b ON b.k = t.k FULL JOIN c ON c.m = b.m",
        "SELECT t.id, b.id, c.id FROM (SELECT * FROM a ORDER BY id LIMIT 2) AS t LEFT JOIN b ON b.k = t.k AND b.m < 3 LEFT JOIN c ON c.m = b.m WHERE c.id IS NULL",
    ]);
}

/// Whether there's a match is only about the right side of an outer join, so that's looked up before it.
#[test]
fn right_of_outer_joins() {
    compare_fixed("right-of-outer", &[
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k = a.k WHERE b.m IN (SELECT m FROM c WHERE x > 5) OR b.m IS NULL",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k = a.k WHERE b.m IN (SELECT m FROM c WHERE x > 5) OR b.x > 20",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k = a.k WHERE b.m NOT IN (SELECT m FROM c WHERE x > 5) OR b.m IS NULL",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k = a.k WHERE NOT (b.m IN (SELECT m FROM c WHERE x > 5) AND b.x > 3)",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k = a.k WHERE b.id IS NULL OR EXISTS (SELECT * FROM c WHERE c.k = b.k AND c.x < b.x)",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k = a.k WHERE EXISTS (SELECT * FROM c WHERE c.m = b.m) = (a.x > 5)",
        "SELECT a.id, b.id, EXISTS (SELECT * FROM c WHERE c.m = b.m AND c.x > 5) FROM a LEFT JOIN b ON b.k = a.k AND b.x > 0",
        "SELECT a.id, b.id, b.m IN (SELECT m FROM c WHERE x > 5), b.m NOT IN (SELECT m FROM c WHERE m IS NOT NULL) FROM a LEFT JOIN b ON b.k = a.k",
        "SELECT a.id, CASE WHEN b.m IN (SELECT m FROM c) THEN 'in' ELSE 'out' END, CASE WHEN b.m IN (SELECT m FROM c) IS NULL THEN 1 END FROM a LEFT JOIN b ON b.k = a.k",
        "SELECT count(*), count(*) FILTER (WHERE b.m IN (SELECT m FROM c WHERE x > 5)), sum(b.x) FILTER (WHERE b.m NOT IN (SELECT m FROM c WHERE x > 5)) FROM a LEFT JOIN b ON b.k = a.k",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k = a.k WHERE EXISTS (SELECT * FROM c WHERE coalesce(b.m, 3) = c.m) OR a.x > 10",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.k = a.k WHERE EXISTS (SELECT * FROM c WHERE c.x = 7 OR b.m IS NULL) OR a.x > 20",
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.k = a.k LEFT JOIN c ON c.m = b.m WHERE c.x IN (SELECT x FROM d) OR b.x IN (SELECT x FROM d) OR c.x IS NULL",
        "SELECT a.id, b.id FROM a FULL JOIN b ON b.k = a.k WHERE b.m IN (SELECT m FROM c WHERE x > 5) OR a.m IN (SELECT m FROM c WHERE x < 5)",
        "SELECT a.id, (SELECT x FROM b WHERE b.id = a.id) IN (SELECT x FROM c) OR a.k = 3 FROM a",
    ]);
}

/// 400 million pairs don't fit into this much memory, and only 200,000 of them match.
#[test]
fn pairs_that_only_a_subquery_connects() {
    let numbers: Vec<i64> = (0..20_000).collect();
    let links: [Vec<i64>; 2] = [7, 13].map(|factor| (0..200_000).map(|number| (number * factor + number / 20_000) % 20_000).collect());
    let column = |values: &[i64]| MemoryColumn::int64(values);
    let expected = |is_wanted: &dyn Fn(i64, i64) -> bool| links[0].iter().zip(&links[1]).filter(|(a, b)| is_wanted(**a, **b)).collect::<std::collections::BTreeSet<_>>().len() as i128;
    let engine = |optimizer: OptimizerOptions| {
        let mut engine = make_engine(Options { threads: 3, query_memory: 60 << 20, optimizer, ..Default::default() });
        for name in ["a", "b"] {
            engine.add(name, MemoryTable::new(vec![("id".into(), column(&numbers)), ("v".into(), column(&numbers))]));
        }
        engine.add("l", MemoryTable::new(vec![("a".into(), column(&links[0])), ("b".into(), column(&links[1]))]));
        engine
    };
    let usual = engine(OptimizerOptions::default());
    let count = |sql: &str| usual.query(sql).map(|result| rows(&result)[0][0].unwrap()).unwrap_or_else(|error| panic!("{sql}: {error}"));
    assert_eq!(count("SELECT count(*) FROM a JOIN b ON b.id IN (SELECT l.b FROM l WHERE l.a = a.id)"), expected(&|_, _| true));
    assert_eq!(count("SELECT count(*) FROM a, b WHERE EXISTS (SELECT * FROM l WHERE l.a = a.id AND l.b = b.id) AND a.v < 100"), expected(&|a, _| a < 100));
    assert_eq!(count("SELECT count(*) FROM a, b WHERE EXISTS (SELECT * FROM l WHERE l.a = a.id AND l.b = b.id AND l.a + 0 < b.v) AND a.v % 10 = 3"), expected(&|a, b| a < b && a % 10 == 3));
    // Something else connects them, but with 40 million pairs.
    assert_eq!(count("SELECT count(*) FROM a, b WHERE a.v % 10 = b.v % 10 AND EXISTS (SELECT * FROM l WHERE l.a = a.id AND l.b = b.id)"), expected(&|a, b| a % 10 == b % 10));
    assert_eq!(count("SELECT count(b.id) FROM a LEFT JOIN b ON b.id IN (SELECT l.b FROM l WHERE l.a = a.id)"), expected(&|_, _| true));
    let without = engine(OptimizerOptions { without: [Optimization::TablesBetween].into(), ..Default::default() });
    assert_eq!(without.query("SELECT count(*) FROM a JOIN b ON b.id IN (SELECT l.b FROM l WHERE l.a = a.id)").unwrap_err().to_string(), "the query needs more than the limit of 60 MB of memory");
}

/// Everything else, for which the values of the outer rows are needed.
#[test]
fn connected_in_any_way() {
    compare_fixed("any", &[
        "SELECT id, (SELECT sum(x) FROM b WHERE b.k = a.k AND b.y < a.y) FROM a",
        "SELECT id, (SELECT count(*) FROM b WHERE b.k = a.k AND (b.x > a.x OR b.m = a.m)) FROM a",
        "SELECT id, (SELECT sum(b.x * a.x) FROM b WHERE b.k = a.k), (SELECT max(b.x + a.id) FROM b WHERE b.k = a.k AND b.m <> a.m) FROM a",
        "SELECT id, (SELECT count(*) FROM (SELECT DISTINCT x FROM b WHERE b.k = a.k)) FROM a",
        "SELECT id, (SELECT max(n) FROM (SELECT m, count(*) AS n FROM b WHERE b.k = a.k GROUP BY m)) FROM a",
        "SELECT id FROM a WHERE x > (SELECT avg(x) FROM b WHERE b.k = a.k AND b.y > (SELECT min(y) FROM c WHERE c.k = a.k AND c.m = b.m))",
        "SELECT id, (SELECT sum(b.y) FROM b WHERE b.k = a.k AND b.x > (SELECT avg(c.x) FROM c WHERE c.m = b.m AND c.y < (SELECT max(d.y) FROM d WHERE d.k = a.k AND d.m = c.m))) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k AND EXISTS (SELECT * FROM c WHERE c.m = b.m AND c.k = a.k))",
        "SELECT id FROM a WHERE m IN (SELECT count(*) FROM b WHERE b.k = a.k GROUP BY b.m, a.m)",
        "SELECT k, (SELECT max(b.x) FROM b WHERE b.k = a.k AND b.m < a.k) FROM a GROUP BY k",
        // Subqueries in `FROM` that depend on the outermost query.
        "SELECT id, (SELECT max(n) + 1 FROM (SELECT count(*) AS n FROM b WHERE b.k = a.k)) FROM a",
        "SELECT id, (SELECT max(n) FROM (SELECT count(*) AS n, sum(x) AS x FROM b WHERE b.k = a.k HAVING count(*) > 1) WHERE x > 3) FROM a",
        "SELECT id, (SELECT count(*) FROM (SELECT * FROM b WHERE b.k = a.k) q JOIN (SELECT k, m, count(*) AS n FROM c WHERE c.x > a.x GROUP BY k, m) r ON q.m = r.m) FROM a",
        "SELECT id, (SELECT count(r.n) + count(*) FROM b LEFT JOIN (SELECT m, count(*) AS n FROM c WHERE c.k = a.k GROUP BY m) r ON b.m = r.m) FROM a",
        "SELECT id, (SELECT count(r.x) + count(*) FROM b LEFT JOIN (SELECT m, x FROM c WHERE c.k = a.k) r ON b.m = r.m) FROM a",
        "SELECT id, (SELECT count(c.x) + count(*) FROM b LEFT JOIN c ON b.m = c.m AND c.k = a.k WHERE b.k = a.k) FROM a",
        "SELECT id, (SELECT count(b.x) + count(*) FROM b RIGHT JOIN c ON b.m = c.m AND c.k = a.k) FROM a",
        "SELECT id, (SELECT count(b.x) + count(*) FROM b RIGHT JOIN (SELECT m, count(*) AS n FROM c WHERE c.k = a.k GROUP BY m) c ON b.m = c.m) FROM a",
        "SELECT id, (WITH q AS (SELECT * FROM b WHERE b.k = a.k), r AS (SELECT m, count(*) AS n FROM q GROUP BY m) SELECT max(r.n) FROM r JOIN q ON r.m = q.m) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM (SELECT m, max(x) AS x FROM b WHERE b.k = a.k GROUP BY m) WHERE x > a.x)",
    ]);
}

/// The first rows are different ones for each outer row.
#[test]
fn limits_for_each_outer_row() {
    compare_fixed("limits", &[
        "SELECT id, (SELECT x FROM b WHERE b.k = a.k ORDER BY x, id LIMIT 1) FROM a",
        "SELECT id, (SELECT x FROM b WHERE b.k = a.k ORDER BY y DESC NULLS LAST, id DESC LIMIT 1) FROM a",
        "SELECT id, (SELECT s FROM b WHERE b.k = a.k ORDER BY s DESC, id LIMIT 1 OFFSET 2) FROM a",
        "SELECT id, (SELECT x FROM b WHERE b.k = a.k AND b.y < a.y ORDER BY y DESC, id LIMIT 1) FROM a",
        "SELECT id FROM a WHERE x IN (SELECT x FROM b WHERE b.k = a.k ORDER BY id LIMIT 3)",
        "SELECT id FROM a WHERE EXISTS (SELECT x FROM b WHERE b.k = a.k OFFSET 2)",
        "SELECT id, (SELECT DISTINCT m FROM b WHERE b.k = a.k ORDER BY m LIMIT 1 OFFSET 1) FROM a",
        "SELECT id, (SELECT m FROM b WHERE b.k = a.k GROUP BY m ORDER BY count(*) DESC, m LIMIT 1) FROM a",
        "SELECT id, (SELECT sum(x) FROM (SELECT x FROM b WHERE b.k = a.k ORDER BY id LIMIT 2)) FROM a",
        "SELECT id, (SELECT x FROM b WHERE b.s = a.s ORDER BY id LIMIT 1), (SELECT count(*) FROM b WHERE b.s = a.s LIMIT 0) FROM a",
        "SELECT id, (SELECT max(x) FROM b WHERE b.k = a.k LIMIT 1), (SELECT max(x) FROM b WHERE b.k = a.k OFFSET 1) FROM a",
    ]);
}

/// `FETCH FIRST` works wherever `LIMIT` does.
#[test]
fn fetch_first() {
    compare_fixed("fetch", &[
        "SELECT id, x FROM a ORDER BY id FETCH FIRST 5 ROWS ONLY",
        "SELECT id FROM a ORDER BY x DESC NULLS LAST, id OFFSET 3 ROWS FETCH NEXT 4 ROWS ONLY",
        "SELECT id FROM a ORDER BY id FETCH NEXT ROW ONLY OFFSET 1 ROW",
        "SELECT k, count(*) FROM a GROUP BY k ORDER BY count(*) DESC, k FETCH FIRST 2 ROWS ONLY",
        "SELECT id, (SELECT x FROM b WHERE b.k = a.k ORDER BY x, id FETCH FIRST 1 ROW ONLY) FROM a",
        "SELECT id, (SELECT sum(x) FROM (SELECT x FROM b WHERE b.k = a.k ORDER BY id OFFSET 1 ROW FETCH FIRST 2 ROWS ONLY)) FROM a",
        "SELECT id FROM a WHERE x IN (SELECT x FROM b ORDER BY id FETCH FIRST 3 ROWS ONLY)",
        "SELECT id FROM a UNION SELECT id + 5 FROM b ORDER BY id DESC FETCH FIRST 3 ROWS ONLY",
        "(SELECT id FROM a ORDER BY id FETCH FIRST 2 ROWS ONLY) UNION ALL (SELECT id FROM b ORDER BY id DESC FETCH FIRST ROW ONLY)",
        "WITH c AS (SELECT id FROM a ORDER BY id DESC FETCH FIRST 4 ROWS ONLY) SELECT sum(id) FROM c",
        "VALUES (1), (2), (3) ORDER BY 1 DESC FETCH FIRST 2 ROWS ONLY",
    ]);
}

/// Only what outer rows need can fail.
#[test]
fn errors_that_no_outer_row_needs() {
    let numbers = |values: &[i64]| MemoryColumn::int64(values);
    let mut engine = engine();
    let large = i64::MAX;
    engine.add("parts", MemoryTable::new(vec![("k".into(), numbers(&[1, 2, 3])), ("is_red".into(), numbers(&[1, 0, 1]))]));
    engine.add("sales", MemoryTable::new(vec![("k".into(), numbers(&[1, 1, 2, 2, 3])), ("x".into(), numbers(&[5, 6, large, large, 7])), ("m".into(), numbers(&[1, 2, 3, 4, 5]))]));
    engine.add("more", MemoryTable::new(vec![("m".into(), numbers(&[1, 2, 3, 3, 5])), ("y".into(), numbers(&[1, 2, large, large, 5]))]));
    let run = |sql: &str| engine.query(sql).map(|result| rows(&result)).map_err(|error| error.to_string());
    // The sum of the second part doesn't fit, but it isn't red.
    let sums = "SELECT k, (SELECT sum(x) FROM sales WHERE sales.k = parts.k) FROM parts";
    assert_eq!(run(&format!("{sums} WHERE is_red = 1")).unwrap(), [[Some(1), Some(11)], [Some(3), Some(7)]]);
    assert_eq!(run(sums).unwrap_err(), "the result of a sum doesn't fit in 64 bits");
    // The same two levels down, where another sum fails.
    let nested = "SELECT k, (SELECT max(x) FROM sales WHERE sales.k = parts.k AND x > (SELECT sum(y) FROM more WHERE more.m = sales.m)) FROM parts";
    assert_eq!(run(&format!("{nested} WHERE is_red = 1")).unwrap(), [[Some(1), Some(6)], [Some(3), Some(7)]]);
    assert_eq!(run(nested).unwrap_err(), "the result of a sum doesn't fit in 64 bits");
    // A condition that fails for the third part, whose group is gone by then. So it can't be checked before grouping.
    let groups = "(SELECT k, count(*) AS n FROM sales GROUP BY k HAVING count(*) > 1) AS t";
    assert_eq!(run(&format!("SELECT k FROM {groups} WHERE 10 // (k - 3) <> 0 ORDER BY k")).unwrap(), [[Some(1)], [Some(2)]]);
    // A condition that fails for the second part, which has no match. So it can't be checked before the subquery.
    let first = "FROM parts, LATERAL (SELECT x FROM sales WHERE sales.k = parts.k AND sales.m < 3 ORDER BY x LIMIT 1) AS s";
    assert_eq!(run(&format!("SELECT parts.k {first} WHERE 10 // (parts.k - 2) <> 0")).unwrap(), [[Some(1)]]);
}

#[test]
fn several_rows_for_a_value() {
    let mut engine = engine();
    let numbers = |values: &[i32]| MemoryColumn::int32(values);
    engine.add("a", MemoryTable::new(vec![("k".into(), numbers(&[1, 2, 3]))]));
    engine.add("b", MemoryTable::new(vec![("k".into(), numbers(&[1, 3, 3])), ("x".into(), numbers(&[10, 30, 31]))]));
    let several = "a subquery that's used as a value has more than one row";
    let run = |sql: &str| engine.query(sql).map(|result| rows(&result)).map_err(|error| error.to_string());
    assert_eq!(run("SELECT k, (SELECT x FROM b WHERE b.k = a.k) FROM a").unwrap_err(), several);
    assert_eq!(run("SELECT k, (SELECT x FROM b WHERE b.k = a.k AND x < 31) FROM a").unwrap(), [[Some(1), Some(10)], [Some(2), None], [Some(3), Some(30)]]);
    assert_eq!(run("SELECT k, (SELECT max(x) FROM b WHERE b.k = a.k GROUP BY x) FROM a").unwrap_err(), several);

    // With several tables, any of them can have several matches.
    engine.add("c", MemoryTable::new(vec![("k".into(), numbers(&[1, 1, 3])), ("y".into(), numbers(&[5, 6, 7]))]));
    let run = |sql: &str| engine.query(sql).map(|result| rows(&result)).map_err(|error| error.to_string());
    for from in [
        "(SELECT x AS n FROM b WHERE b.k = a.k GROUP BY x) AS t",
        "(SELECT a.k + x AS n FROM b WHERE b.k = a.k) AS t",
        "(SELECT DISTINCT 1 AS n, x FROM b WHERE b.k = a.k) AS t",
        "(SELECT y AS n, k FROM c) AS t JOIN b ON b.k = t.k WHERE b.k = a.k AND x < 30",
        "b, LATERAL (SELECT y AS n FROM c WHERE c.k = b.k GROUP BY y) AS t WHERE b.k = a.k AND x < 30",
        "b LEFT JOIN (SELECT k, y AS n FROM c) AS t ON t.k = b.k WHERE b.k = a.k AND x < 30",
    ] {
        for value in ["n", "a.k", "5"] {
            let sql = format!("SELECT k, (SELECT {value} FROM {from}) FROM a");
            assert_eq!(run(&sql).unwrap_err(), several, "{sql}");
        }
    }
    let in_order = |sql: &str| run(&format!("{sql} ORDER BY k")).unwrap();
    assert_eq!(in_order("SELECT k, (SELECT n FROM (SELECT x AS n FROM b WHERE b.k = a.k AND x < 31 GROUP BY x) AS t) FROM a"), [[Some(1), Some(10)], [Some(2), None], [Some(3), Some(30)]]);
    assert_eq!(in_order("SELECT k, (SELECT y FROM b JOIN c ON b.k = c.k WHERE b.k = a.k AND x < 31 AND y > 5) FROM a"), [[Some(1), Some(6)], [Some(2), None], [Some(3), Some(7)]]);
    // Only the first row has several, and the filter leaves it out.
    assert_eq!(in_order("SELECT k, (SELECT y FROM b JOIN c ON b.k = c.k WHERE b.k = a.k AND x < 31) FROM a WHERE k > 1"), [[Some(2), None], [Some(3), Some(7)]]);
}

/// A subquery decides whether a condition is true, but nothing is known about it until it has run. That matters in another subquery with several tables, because
/// these are planned before that.
#[test]
fn conditions_about_values_that_are_not_known_yet() {
    let conditions = [
        "{} IS NULL",
        "{} IS NOT NULL",
        "NOT ({} IS NOT NULL)",
        "{} + 1 IS NULL",
        "CASE WHEN {} IS NULL THEN a.m > 2 ELSE false END",
        "a.m > 2 AND ({} IS NULL OR a.k = 1)",
        "a.m IS NOT NULL AND ({} + a.m) IS NULL",
        "coalesce({}, 7) = 7",
        "({} > 3) IS NOT TRUE",
    ];
    let mut queries = vec![];
    for value in ["(SELECT max(c.k) FROM c WHERE c.k < -1000)", "(SELECT max(c.k) FROM c)", "(SELECT c.k FROM c WHERE c.k IS NULL LIMIT 1)"] {
        for condition in conditions {
            let condition = condition.replace("{}", value);
            for joins in ["a JOIN b ON a.k = b.k", "a LEFT JOIN b ON a.k = b.k", "a", "a JOIN b ON a.k = b.k AND a.m = b.m JOIN d ON d.k = b.k"] {
                queries.push(format!("SELECT (SELECT count(*) FROM {joins} WHERE {condition})"));
                queries.push(format!("SELECT count(*) FROM {joins} WHERE {condition}"));
            }
            queries.push(format!("SELECT count(*) FROM a LEFT JOIN b ON a.k = b.k AND {condition}"));
            queries.push(format!("SELECT e.k, (SELECT count(*) FROM a JOIN b ON a.k = b.k WHERE a.k = e.k AND {condition}) FROM e"));
        }
    }
    compare_fixed("not-known-yet", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// Then nothing has to be read, but some queries still have a row.
#[test]
fn conditions_that_no_row_passes() {
    let within = |sql: &str| format!("SELECT * FROM ({sql}) AS t WHERE 1 = (SELECT NULL::INTEGER)");
    let queries = [
        "SELECT k, x FROM a",
        "SELECT k, count(*) FROM a GROUP BY k",
        "SELECT count(*), max(x) FROM a",
        "SELECT k, count(*) FROM a GROUP BY ROLLUP (k)",
        "SELECT k, m, sum(x) FROM a GROUP BY GROUPING SETS ((k), (m))",
        "SELECT k, sum(x) OVER (PARTITION BY k), count(*) OVER () FROM a",
        "SELECT k, count(*) OVER () FROM (SELECT count(*) AS k FROM a) AS u",
        "SELECT a.k, b.x FROM a LEFT JOIN b ON a.k = b.k",
        "SELECT a.k, b.x FROM a FULL JOIN b ON a.k = b.k",
        "SELECT k FROM a ORDER BY k LIMIT 3",
        "SELECT k FROM a UNION ALL SELECT m FROM b",
        "SELECT k FROM a EXCEPT SELECT m FROM b",
        "SELECT DISTINCT k FROM a",
    ];
    let whole = queries.iter().flat_map(|sql| [within(sql), format!("SELECT count(*) FROM ({}) AS u", within(sql))]);
    let own = ["SELECT count(*), sum(x) FROM a HAVING 1 = 2", "SELECT k, count(*) FROM a GROUP BY ROLLUP (k) HAVING 1 = 2", "SELECT k, count(*) OVER () FROM a WHERE 1 = 2"];
    let all: Vec<String> = whole.chain(own.map(String::from)).collect();
    compare_fixed("no-row", &all.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

#[test]
fn tables_from_subqueries() {
    compare_fixed("tables", &[
        "SELECT k, n FROM (SELECT k, count(*) AS n FROM a GROUP BY k) WHERE n > 1 AND k < 7",
        // Whether there's a match is never null, but there may be no row at all.
        "WITH t AS (SELECT id, EXISTS (SELECT * FROM c WHERE c.k = b.k) AS f FROM b WHERE x > 5) SELECT a.id, t.f FROM a LEFT JOIN t ON t.id = a.id",
        "WITH t AS (SELECT id, k IN (SELECT m FROM c) AS f FROM b WHERE x > 5) SELECT a.id, t.id, t.f, t.f IS NULL FROM a FULL JOIN t ON t.id = a.x",
        "SELECT id, (SELECT a.k IN (SELECT m FROM c) WHERE a.x > 5) FROM a",
        "SELECT id, (SELECT a.k IN (SELECT m FROM c) FROM b WHERE b.id = a.x) FROM a",
        // The condition about `a` is only for the first one of the two.
        "SELECT id, (SELECT count(*) FROM (SELECT d.k FROM d JOIN b ON d.k = b.k AND b.x > a.x) AS s RIGHT JOIN (SELECT c.k FROM c LEFT JOIN e ON c.m = e.m) AS t ON s.k = t.k) FROM a",
        "SELECT id, (SELECT count(*) FROM d JOIN b ON d.k = b.k AND a.x > 5 RIGHT JOIN (SELECT c.k FROM c LEFT JOIN e ON c.m = e.m) AS t ON d.k = t.k) FROM a",
        // Here, a row without a match in the first subquery can still have one in the second.
        "SELECT id FROM a WHERE (SELECT count(*) FROM b WHERE b.k = a.k) IN (SELECT m FROM c)",
        "SELECT id FROM a WHERE coalesce((SELECT max(m) FROM b WHERE b.k < a.k), 0) IN (SELECT m FROM c)",
        "SELECT a.id FROM a LEFT JOIN (SELECT k, count(*) AS n FROM b GROUP BY k) AS t ON t.k = a.k WHERE EXISTS (SELECT * FROM c WHERE c.m = coalesce(t.n, 0))",
        // Groups over ranges, and then groups of these.
        "SELECT DISTINCT m FROM (SELECT a.x, max(d.x) AS m FROM a JOIN d ON d.x < a.x GROUP BY a.x) AS t",
        "SELECT m % 3, count(*), sum(x) FROM (SELECT a.x, max(d.x) AS m FROM a JOIN d ON d.x < a.x GROUP BY a.x) AS t GROUP BY 1",
        // Once the subquery has run, it's known that the list is the same for all rows, so none of its columns is needed for that.
        "SELECT [q.k % 3][q.m:] FROM (SELECT DISTINCT c.s, c.x, a.k, a.m FROM c JOIN a ON c.k = a.k WHERE a.id = 0) AS q LEFT JOIN b ON b.id = q.x",
        "SELECT n, count(*), sum(k) FROM (SELECT k, count(*) AS n, sum(x) FROM a GROUP BY k) GROUP BY n",
        "SELECT avg(n), max(s) FROM (SELECT m, count(DISTINCT k) AS n, max(s) AS s FROM a GROUP BY m HAVING count(*) > 1)",
        "SELECT n FROM (SELECT count(*) AS n FROM a) WHERE n > 2",
        "SELECT n, count(*) FROM (SELECT count(*) AS n FROM a) GROUP BY n",
        "SELECT count(*) FROM (SELECT DISTINCT k, m FROM a)",
        "SELECT m, count(*) FROM (SELECT DISTINCT k, m FROM a) WHERE k > 2 GROUP BY m",
        "SELECT x FROM (SELECT x, id FROM a ORDER BY id LIMIT 7) WHERE x > 3",
        "SELECT x + 1 FROM (SELECT x, id FROM a ORDER BY id DESC LIMIT 7 OFFSET 2) LIMIT 3 OFFSET 1",
        "SELECT sum(x), count(*) FROM (SELECT x FROM a ORDER BY id LIMIT 10)",
        "SELECT count(*) FROM (SELECT x FROM a LIMIT 10)",
        "SELECT count(*) FROM (SELECT x FROM a OFFSET 3)",
        "SELECT a.id, b.n, b.s FROM a JOIN (SELECT k, count(*) AS n, max(s) AS s FROM b GROUP BY k) AS b ON a.k = b.k WHERE b.n > 1",
        "SELECT a.k, b.n, c.n FROM (SELECT k, sum(x) AS n FROM a GROUP BY k) a, (SELECT k, count(*) AS n FROM b GROUP BY k) b, (SELECT DISTINCT k, m AS n FROM c) c WHERE a.k = b.k AND b.k = c.k",
        "SELECT count(*) FROM a JOIN (SELECT id, k FROM b ORDER BY id LIMIT 3) AS b USING (k)",
        "SELECT * FROM (SELECT * FROM (SELECT s, sum(x) AS x FROM a GROUP BY s) WHERE x > 5) WHERE s LIKE '%1%' OR s = 'x'",
        "SELECT length(s), regexp_replace(s, '[0-9]', 'n'), n FROM (SELECT s, count(*) AS n FROM a GROUP BY s) WHERE regexp_matches(s, 'o|1') OR s IS NULL",
        "SELECT day, n FROM (SELECT day, money, count(*) AS n FROM a GROUP BY day, money) WHERE money > 3 AND day > '1994-08-23'",
        "WITH q AS (SELECT k, count(*) AS n FROM a GROUP BY k) SELECT q.k, r.n FROM q JOIN q AS r ON q.k = r.n",
        "WITH q AS (SELECT k, sum(y) AS n FROM a GROUP BY k) SELECT k FROM q WHERE n = (SELECT max(n) FROM q)",
        "WITH q AS (SELECT k, m FROM a), r AS (SELECT k, count(*) AS n FROM q GROUP BY k), q2 AS (SELECT max(n) AS n FROM r) SELECT r.k FROM r, q2 WHERE r.n = q2.n",
        "WITH q AS (SELECT 1 AS n) SELECT (WITH q AS (SELECT n + 1 AS n FROM q) SELECT n FROM q), n FROM q",
        "WITH q AS (SELECT k, s FROM a ORDER BY id LIMIT 5) SELECT count(*) FROM q WHERE k > (SELECT min(k) FROM q WHERE s IS NOT NULL)",
        "WITH q (z) AS (VALUES (1), (2), (3)) SELECT a.id, z FROM a JOIN q ON a.k = q.z",
    ]);
}

#[test]
fn queries_without_a_table() {
    compare_fixed("no-table", &[
        "SELECT 42",
        "SELECT 42 AS n, 'a text that is longer than 12 bytes', NULL, 1.50, DATE '1994-01-01', true",
        "SELECT count(*)",
        "SELECT count(*), sum(5), max('x') WHERE false",
        "SELECT 1 WHERE false",
        "SELECT 1 WHERE true ORDER BY 1 LIMIT 5",
        "SELECT * FROM (SELECT 1 AS n) WHERE n = 1",
        "VALUES (1, 'a'), (2, 'b')",
        "VALUES (1), (2), (NULL) ORDER BY 1 DESC LIMIT 2",
        "SELECT col1, col0 + 1 FROM (VALUES (1, 'a'), (2, NULL), (3, 'a text that is longer than 12 bytes'))",
        "SELECT b, sum(a) FROM (VALUES (1, 'x'), (2.5, 'y'), (3, 'x')) AS t (a, b) GROUP BY b",
        "SELECT a.id, t.n FROM a, (VALUES (1, 'one'), (3, 'three')) t(k, n) WHERE a.k = t.k",
        "SELECT * FROM (VALUES ((SELECT max(x) FROM a), 1 + 1), (5, (SELECT count(*) FROM b)))",
        "SELECT 2 * (SELECT 21), (SELECT count(*) FROM a), EXISTS (SELECT 1)",
        "SELECT s.n, a.id FROM a, (SELECT 3 AS n) AS s WHERE a.k = s.n",
        // Joins whose left side has no table, but still a row.
        "SELECT 1 WHERE 5 IN (SELECT x FROM a)",
        "SELECT 1 WHERE 3 IN (SELECT id FROM a)",
        "SELECT 1 WHERE -5 NOT IN (SELECT id FROM a)",
        "SELECT 1 WHERE -5 NOT IN (SELECT x FROM a)",
        // Nothing but that row is left.
        "SELECT 1 WHERE -5 NOT IN (SELECT x FROM a WHERE false)",
        "SELECT 3 IN (SELECT id FROM a), NULL IN (SELECT id FROM a), 3 NOT IN (SELECT id FROM a WHERE false)",
        "SELECT * FROM (SELECT 7 AS s) t WHERE s IN (SELECT x FROM b)",
        "SELECT * FROM (SELECT 3 AS s) t WHERE s IN (SELECT id FROM a) AND s NOT IN (SELECT id FROM b WHERE id > 100) AND NOT EXISTS (SELECT * FROM a WHERE a.id = -s)",
        "SELECT s, (SELECT count(*) FROM a WHERE a.id < s) FROM (SELECT 3 AS s) t WHERE s NOT IN (SELECT a.id + 100 FROM a JOIN b ON a.k = b.k)",
        "SELECT s, n FROM (SELECT 3 AS s) t LEFT JOIN (SELECT 4 AS n) u ON s < n AND n IN (SELECT id FROM a)",
        "SELECT a.id, n FROM a, LATERAL (SELECT a.id + 1 AS n WHERE 3 IN (SELECT id FROM b)) s",
        "SELECT count(*) FROM (SELECT 1 AS one WHERE 5 IN (SELECT id FROM a) UNION ALL SELECT 2 WHERE 6 NOT IN (SELECT id FROM a))",
    ]);
}

/// The queries around it can be of any kind, and only the innermost one reads a table.
#[test]
fn forty_levels() {
    let nested = |inner: &str, around: &dyn Fn(usize, String) -> String| (1..40).fold(inner.to_string(), |sql, level| around(level, sql));
    let queries = [
        nested("SELECT max(x) FROM a", &|level, sql| format!("SELECT ({sql}) + {}", level % 3)),
        nested("SELECT x, id FROM a", &|level, sql| format!("SELECT x + 1 AS x, id FROM ({sql}) WHERE x <> {level}")),
        nested("SELECT x, id FROM a", &|level, sql| format!("SELECT max(x) + 1 AS x, id FROM ({sql}) WHERE id <> {level} GROUP BY id")),
        nested("SELECT x, id FROM a", &|level, sql| format!("SELECT x, id FROM ({sql}) ORDER BY id LIMIT {}", 50 - level)),
        nested("SELECT max(x) FROM a", &|level, sql| format!("SELECT count(*) FROM {} WHERE x > ({sql})", TABLES[level % 5])),
        nested("SELECT x FROM a WHERE x > 20", &|level, sql| format!("SELECT x FROM {} WHERE {}EXISTS ({sql})", TABLES[level % 5], if level % 3 == 0 { "NOT " } else { "" })),
    ];
    compare_fixed("forty", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// `check` ignores the order of rows, so this looks at it on its own.
#[test]
fn the_order_of_a_subquery_stays() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int32(&(0..300_000i64).map(|i| (i * 7919 % 300_007) as i32).collect::<Vec<_>>()))]));
    let numbers = |sql: &str| cells(&engine.query(sql).unwrap()).into_iter().map(|row| row[0].as_ref().unwrap().number()).collect::<Vec<_>>();
    let sorted = numbers("SELECT x FROM t ORDER BY x");
    assert!(sorted.is_sorted());
    assert_eq!(numbers("SELECT x FROM (SELECT x FROM t ORDER BY x)"), sorted);
    assert_eq!(numbers("SELECT x FROM (SELECT x FROM t ORDER BY x) WHERE x > 5 LIMIT 3"), [6, 7, 8]);
    assert_eq!(numbers("SELECT y - 1 FROM (SELECT x + 1 AS y FROM t ORDER BY x DESC) LIMIT 2"), [sorted[299_999], sorted[299_998]]);
    // This one is stored in between, and has several morsels.
    assert_eq!(numbers("SELECT x FROM (SELECT x FROM t ORDER BY x LIMIT 200000) WHERE x >= 10"), sorted[10..200_000]);
    assert_eq!(numbers("SELECT x FROM (SELECT x FROM t LIMIT 5) OFFSET 1"), numbers("SELECT x FROM t LIMIT 4 OFFSET 1"));
}

/// Window functions without an order of their own go by the one of the subquery that they read, as in PostgreSQL and DuckDB.
#[test]
fn windows_keep_the_order_of_a_subquery() {
    compare_fixed("order-for-windows", &[
        "SELECT id, row_number() OVER () AS n FROM (SELECT id FROM a ORDER BY x, id)",
        "SELECT id, x, row_number() OVER () AS n FROM (SELECT id, x FROM a ORDER BY x DESC NULLS FIRST, id DESC)",
        "SELECT id, row_number() OVER () AS n FROM (SELECT id FROM a ORDER BY s || k, id) WHERE id % 3 > 0",
        "SELECT id, row_number() OVER () AS n FROM (SELECT * FROM (SELECT id, x FROM a ORDER BY x, id) WHERE x > 3)",
        "SELECT id, lag(id) OVER () AS l, lead(id, 2) OVER () AS m, ntile(3) OVER () AS n FROM (SELECT id FROM a ORDER BY x, id)",
        "SELECT id, first_value(id) OVER () AS f, last_value(id) OVER () AS l, nth_value(id, 2) OVER () AS n FROM (SELECT id FROM a ORDER BY x DESC, id)",
        "SELECT id, sum(x) OVER (ROWS UNBOUNDED PRECEDING) AS s, count(x) OVER (ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING) AS n FROM (SELECT id, x FROM a ORDER BY y, id)",
        // Of the best rows, and only some of them.
        "SELECT id, row_number() OVER () AS n FROM (SELECT id FROM a ORDER BY x DESC, id LIMIT 10)",
        "SELECT id, row_number() OVER () AS n FROM (SELECT id FROM a ORDER BY x DESC, id LIMIT 10 OFFSET 3) WHERE id % 2 = 0",
        "SELECT * FROM (SELECT id, row_number() OVER () AS n FROM (SELECT id FROM a ORDER BY x DESC, id)) WHERE n <= 3",
        // Of groups, other windows, and both sides of a `UNION`.
        "SELECT k, n, row_number() OVER () AS place FROM (SELECT k, count(*) AS n FROM a GROUP BY k ORDER BY n DESC, k)",
        "SELECT id, s, row_number() OVER () AS n FROM (SELECT id, sum(x) OVER (ORDER BY id) AS s FROM a ORDER BY s, id)",
        "SELECT id, row_number() OVER () AS n FROM (SELECT id FROM a WHERE k < 4 UNION ALL SELECT id + 1000 FROM b ORDER BY 1 DESC)",
        "SELECT id, other, row_number() OVER () AS n FROM (SELECT a.id, b.id AS other FROM a JOIN b ON a.k = b.k ORDER BY a.x, a.id, b.id)",
        // Next to functions with an order of their own, and to those of whole partitions.
        "SELECT id, row_number() OVER () AS n, rank() OVER (ORDER BY y) AS r, row_number() OVER (ORDER BY id) AS m FROM (SELECT id, y FROM a ORDER BY x, id)",
        // Read twice, so it's stored.
        "WITH w AS (SELECT id, x FROM a ORDER BY x DESC, id) SELECT id, row_number() OVER () AS n, (SELECT count(*) FROM w) AS c FROM w",
    ]);
    // Within partitions, both of the others lose that order, because they sort by the key of the partition. With us, it stays.
    compare_rewritten("order-within-partitions", &[
        (
            "SELECT id, k, row_number() OVER (PARTITION BY k) AS n, lag(id) OVER (PARTITION BY k) AS l FROM (SELECT id, k FROM a ORDER BY x, id)",
            "SELECT id, k, row_number() OVER (PARTITION BY k ORDER BY x, id) AS n, lag(id) OVER (PARTITION BY k ORDER BY x, id) AS l FROM a",
        ),
        ("SELECT id, k, row_number() OVER (PARTITION BY k) AS n FROM (SELECT id, k FROM a ORDER BY k DESC, x, id)", "SELECT id, k, row_number() OVER (PARTITION BY k ORDER BY x, id) AS n FROM a"),
        ("SELECT id FROM (SELECT id, k FROM a ORDER BY x DESC, id) QUALIFY row_number() OVER (PARTITION BY k) = 1", "SELECT id FROM a QUALIFY row_number() OVER (PARTITION BY k ORDER BY x DESC, id) = 1"),
    ]);
}

/// So does the result, if that's the only order.
#[test]
fn rows_with_windows_keep_the_order_of_a_subquery() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int32(&(0..300_000i64).map(|i| (i * 7919 % 300_007) as i32).collect::<Vec<_>>()))]));
    for (sql, count) in [
        ("SELECT n, x FROM (SELECT x, row_number() OVER () AS n FROM (SELECT x FROM t ORDER BY x DESC))", 300_000),
        ("SELECT row_number() OVER () AS n, x FROM (SELECT x FROM t ORDER BY x DESC) LIMIT 5", 5),
        ("SELECT row_number() OVER () AS n, x FROM (SELECT x FROM t ORDER BY x DESC LIMIT 200000)", 200_000),
        // The rows are joined with the other two before that.
        ("SELECT n, x FROM (SELECT x, row_number() OVER () AS n, count(*) OVER (PARTITION BY x % 7) AS c, sum(x) OVER () AS s FROM (SELECT x FROM t ORDER BY x DESC)) ORDER BY n", 300_000),
    ] {
        let rows = cells(&engine.query(sql).unwrap());
        let column = |number: usize| rows.iter().map(|row| row[number].as_ref().unwrap().number()).collect::<Vec<_>>();
        assert_eq!(column(0), (1..=count).collect::<Vec<_>>(), "{sql}");
        assert!(column(1).is_sorted_by(|a, b| a > b), "{sql}");
    }
    // Also if they're the same for all rows.
    for function in ["sum(x) OVER ()", "count(*) OVER ()", "lag(x) OVER ()", "first_value(x) OVER ()"] {
        let sql = format!("SELECT x, {function} FROM (SELECT x FROM t ORDER BY x DESC)");
        let rows = cells(&engine.query(&sql).unwrap());
        assert!(rows.len() == 300_000 && rows.is_sorted_by(|a, b| a[0].as_ref().unwrap().number() > b[0].as_ref().unwrap().number()), "{sql}");
    }
}

#[test]
fn errors() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int32(&[1, 2, i32::MAX])), ("y".into(), MemoryColumn::int32(&[1, 1, 2]))]));
    let several = "a subquery that's used as a value has more than one row";
    for (sql, expected) in [
        ("SELECT (SELECT x FROM t)", several),
        // Also if no row needs it.
        ("SELECT (SELECT x FROM t) FROM t WHERE false", several),
        ("SELECT (SELECT x, y FROM t)", "not supported: a subquery with 2 columns as a value"),
        ("SELECT (SELECT z FROM t)", "there is no column `z`"),
        // Nothing runs if there's a mistake anywhere else.
        ("SELECT nothing, (SELECT x FROM t) FROM t", "there is no column `nothing`"),
        ("SELECT * FROM (SELECT max(x) AS x FROM t) AS s WHERE s.y = 1", "there is no column `s.y`"),
        ("SELECT x FROM t WHERE x > (SELECT max(x + 1) FROM t)", "the result of a calculation or a cast is out of range for its type"),
    ] {
        assert_eq!(engine.query(sql).unwrap_err().to_string(), expected, "{sql}");
    }
    // What isn't used can't fail, and neither can a group that the condition removes.
    for (sql, expected) in [
        ("SELECT n FROM (SELECT y, max(x + 1) AS big, count(*) AS n FROM t GROUP BY y) ORDER BY n", vec![1, 2]),
        ("SELECT big FROM (SELECT y, max(x + 1) AS big FROM t GROUP BY y) WHERE y = 1", vec![3]),
    ] {
        assert_eq!(rows(&engine.query(sql).unwrap()), expected.into_iter().map(|number| vec![Some(number)]).collect::<Vec<_>>(), "{sql}");
    }
}

/// Results count towards the limit of the whole statement.
#[test]
fn stored_results_need_memory() {
    let run = |megabytes: usize| {
        let mut engine = make_engine(Options { threads: 3, query_memory: megabytes << 20, ..Default::default() });
        engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&(0..1_000_000).collect::<Vec<_>>()))]));
        engine.query("SELECT max(x) FROM (SELECT x FROM t LIMIT 900000) WHERE x > 5").map(|result| rows(&result)).map_err(|error| error.to_string())
    };
    assert_eq!(run(200).unwrap(), [[Some(899_999)]]);
    assert_eq!(run(4).unwrap_err(), "the query needs more than the limit of 4 MB of memory");
}

/// Each of them fits, but not all together. They stay because two queries read each one.
#[test]
fn several_stored_results_need_memory() {
    let numbers = 1..=6;
    let named: Vec<String> = numbers.clone().map(|number| format!("q{number} AS (SELECT x + {number} AS x FROM t LIMIT 900000)")).collect();
    let values: Vec<String> = numbers.map(|number| format!("(SELECT max(x) FROM q{number}) - (SELECT min(x) FROM q{number})")).collect();
    let run = |megabytes: usize| {
        let mut engine = make_engine(Options { threads: 3, query_memory: megabytes << 20, ..Default::default() });
        engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&(0..1_000_000).collect::<Vec<_>>()))]));
        engine.query(&format!("WITH {} SELECT {}", named.join(", "), values.join(" + "))).map(|result| rows(&result)).map_err(|error| error.to_string())
    };
    assert_eq!(run(200).unwrap(), [[Some(6 * 899_999)]]);
    assert_eq!(run(35).unwrap_err(), "the query needs more than the limit of 35 MB of memory");
}

/// A subquery with a limit for each outer row stores its rows before it knows which ones are the first. So `WHERE` has to come first,
/// although a join runs before it in the text.
#[test]
fn outer_rows_are_filtered_first() {
    let mut engine = make_engine(Options { threads: 3, query_memory: 60 << 20, ..Default::default() });
    let numbers: Vec<i64> = (0..5000).collect();
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&numbers)), ("v".into(), MemoryColumn::int64(&numbers))]));
    let count = |sql: &str| engine.query(sql).map(|result| rows(&result)[0][0].unwrap()).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let first_two = "(SELECT * FROM t AS s WHERE s.id < t.id ORDER BY s.id DESC LIMIT 2) AS s";
    assert_eq!(count(&format!("SELECT count(*) FROM t, LATERAL {first_two} WHERE t.id < 200")), 397);
    assert_eq!(count(&format!("SELECT count(*) FROM t JOIN LATERAL {first_two} ON t.id < 200 AND s.v >= 0")), 397);
    assert_eq!(count(&format!("SELECT count(*) FROM t LEFT JOIN LATERAL {first_two} ON true WHERE t.id < 200")), 398);
    assert_eq!(count(&format!("SELECT count(*) FROM t JOIN t AS u ON t.id = u.id LEFT JOIN LATERAL {first_two} ON true WHERE u.v < 200 AND s.v IS NOT NULL")), 397);
    assert_eq!(count(&format!("SELECT count(*) FROM t AS u RIGHT JOIN t ON t.id = u.id LEFT JOIN LATERAL {first_two} ON true WHERE t.id < 200")), 398);
    assert_eq!(count("SELECT count((SELECT s.v FROM t AS s WHERE s.id < t.id ORDER BY s.id DESC LIMIT 1)) FROM t WHERE t.id < 200"), 199);
    assert_eq!(count("SELECT count(*) FROM t WHERE (SELECT s.v FROM t AS s WHERE s.id < t.id ORDER BY s.id DESC LIMIT 1) >= 0 AND t.id < 200"), 199);
    assert_eq!(count("SELECT count(*) FROM t LEFT JOIN t AS u ON t.id = u.id AND u.v > (SELECT s.v FROM t AS s WHERE s.id < t.id AND s.v < u.v ORDER BY s.id DESC LIMIT 1) WHERE t.id < 200"), 200);
    // Here, the condition that connects it with the query around it has to come first. Otherwise, the subquery in the middle runs for all
    // combinations of `t` and `u`.
    let nested = "(SELECT count(*) FROM t AS u, LATERAL (SELECT * FROM t AS s WHERE s.id < u.id AND s.v < t.v ORDER BY s.id DESC LIMIT 2) AS s WHERE u.id = t.id)";
    assert_eq!(count(&format!("SELECT sum({nested}) FROM t WHERE t.id < 200")), 397);
}

/// Of 12.5 million pairs, only the first two of each outer row are kept while they are made. All of them together don't fit.
#[test]
fn only_the_first_rows_of_each_value_are_kept() {
    let mut engine = make_engine(Options { threads: 3, query_memory: 60 << 20, ..Default::default() });
    let numbers: Vec<i64> = (0..5000).collect();
    let texts: Vec<Option<String>> = numbers.iter().map(|number| (number % 7 > 0).then(|| format!("a text that's too long for a number: {}", number % 100))).collect();
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&numbers)), ("s".into(), MemoryColumn::text(&texts))]));
    let run = |sql: &str| engine.query(sql).map(|result| rows(&result)).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let first = "(SELECT s.id, s.s FROM t AS s WHERE s.id < t.id ORDER BY s.id DESC LIMIT 2)";
    assert_eq!(run(&format!("SELECT count(*), sum(t.id - s.id), count(s.s) FROM t, LATERAL {first} AS s")), [[Some(9997), Some(4999 + 2 * 4998), Some(8568)]]);
    // One value has 12.5 million rows, and the other three have 10,000 to 15,000.
    let of_groups = "(SELECT s.id, u.id AS other FROM t AS s, t AS u WHERE s.id + u.id < 5000 AND CASE WHEN s.id < 10 THEN s.id % 4 ELSE 0 END = v.id ORDER BY s.id, u.id DESC LIMIT 3 OFFSET 1)";
    assert_eq!(run(&format!("SELECT count(*), sum(s.id * 10000 + s.other) FROM (SELECT id FROM t WHERE id < 4) AS v, LATERAL {of_groups} AS s")), [[Some(12), Some(239_946)]]);
    // Sorted by text, and with text as the value from outside.
    let by_text = "(SELECT s.id FROM t AS s, t AS u WHERE s.s = v.s AND u.id < 1000 ORDER BY s.s, s.id LIMIT 1)";
    assert_eq!(run(&format!("SELECT count(*), sum(s.id) FROM (SELECT DISTINCT s FROM t WHERE id < 50) AS v, LATERAL {by_text} AS s")), [[Some(42), Some(1029)]]);
}

// ---- Real data ----

/// The ones that need them. All others are among the tests for joins and expressions.
#[test]
fn tpch_subqueries() {
    compare_real(&[2, 4, 11, 13, 15, 16, 17, 18, 20, 21, 22].map(tpch_query), true);
}

/// A subquery without any rows is null, but it keeps its type, also if that's known while planning. So a text next to it becomes a number, and not the other way around.
#[test]
fn nulls_keep_their_type() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("n".into(), MemoryColumn::int32(&[1, 2])), ("b".into(), MemoryColumn::int64(&[1, 2])), ("s".into(), MemoryColumn::text(&[Some("a"), Some("b")]))]));
    for column in ["n", "b"] {
        for nothing in [format!("(SELECT max({column}) FROM t WHERE false)"), format!("(SELECT {column} FROM t WHERE {column} > 100)"), format!("(SELECT max({column}) FROM t WHERE s = 'c')")] {
            for (sql, expected) in [
                (format!("SELECT coalesce({nothing}, '2') + 1"), "3"),
                (format!("SELECT greatest({nothing}, '10', '9')"), "10"),
                (format!("SELECT CASE WHEN true THEN '7' ELSE {nothing} END + 1"), "8"),
                (format!("SELECT {nothing} IS NULL"), "true"),
                (format!("SELECT {nothing} + 1"), "NULL"),
                (format!("SELECT count(*) FROM t LIMIT {nothing}"), "2"),
            ] {
                assert_eq!(crate::conveniences::rows(&engine, &sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1, [expected], "{sql}");
            }
        }
    }
}
