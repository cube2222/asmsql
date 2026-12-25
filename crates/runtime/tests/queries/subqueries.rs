//! Subqueries of all kinds, compared with DuckDB. Random ones are nested up to five levels deep, in every place where an expression
//! can be.

use crate::{common::*, memory::table};
use runtime::{Engine, Options, Type};
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
};

// ---- Random queries ----

/// All tables have the same columns, but different rows.
const TABLES: [&str; 5] = ["a", "b", "c", "d", "e"];

/// Tables with few different values, so that subqueries often have a match, no match, or several ones. One of them is empty now and
/// then.
fn random_tables(random: &mut Random) -> Vec<Vec<TestColumn>> {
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

/// What a value is, as far as the queries care.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Number,
    Money,
    Text,
    Day,
}

const COLUMNS: [(&str, Kind); 8] =
    [("k", Kind::Number), ("m", Kind::Number), ("x", Kind::Number), ("y", Kind::Number), ("money", Kind::Money), ("s", Kind::Text), ("day", Kind::Day), ("id", Kind::Number)];

/// Something that an expression can use: a column, or the key or aggregate of a group.
type Named = (String, Kind);

/// How a subquery may refer to the queries around it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Correlated {
    Never,
}

struct Generator<'r> {
    random: &'r mut Random,
    correlated: Correlated,
    /// So that all tables have different names.
    aliases: usize,
}

/// What an expression can use: its own query first, and then those around it.
type Scopes<'s> = &'s [Vec<Named>];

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
        let own = scopes.first().map(of).unwrap_or_default();
        (!own.is_empty()).then(|| self.random.pick(&own).clone())
    }

    fn constant(&mut self, kind: Kind) -> String {
        match kind {
            Kind::Number => (self.below(40) as i64 - 10).to_string(),
            Kind::Money => format!("{}.{:02}", self.below(30), self.below(100)),
            Kind::Text => format!("'{}'", self.pick(&["", "x", "two", "a longer text with 2", "zzz"])),
            Kind::Day => format!("DATE '1994-08-{:02}'", 20 + self.below(12)),
        }
    }

    fn value(&mut self, kind: Kind, scopes: Scopes, depth: usize) -> String {
        if depth > 0 && self.below(4) == 0 {
            return self.scalar(kind, scopes, depth - 1);
        }
        let column = self.column(kind, scopes);
        match self.below(10) {
            0 => self.constant(kind),
            1 if kind == Kind::Number => format!("({} + {})", self.value(kind, scopes, depth), self.value(kind, scopes, 0)),
            2 if kind == Kind::Number => format!("length({})", self.value(Kind::Text, scopes, depth)),
            3 => format!("CASE WHEN {} THEN {} ELSE {} END", self.condition(scopes, depth), self.value(kind, scopes, depth / 2), self.value(kind, scopes, 0)),
            4 => format!("coalesce({}, {})", self.value(kind, scopes, depth), self.constant(kind)),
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
        match self.below(12) {
            0 => format!("({} AND {})", self.condition(scopes, depth), self.condition(scopes, depth / 2)),
            1 | 2 => format!("({} OR {})", self.condition(scopes, depth), self.condition(scopes, depth / 2)),
            3 => format!("NOT ({})", self.condition(scopes, depth)),
            4 => format!("{} IS {}NULL", self.value(kind, scopes, depth), self.pick(&["", "NOT "])),
            5 => format!("{} IN ({}, {})", self.value(kind, scopes, depth), self.constant(kind), self.constant(kind)),
            _ => format!("{} {} {}", self.value(kind, scopes, depth), self.pick(&["=", "<>", "<", "<=", ">", ">="]), self.value(kind, scopes, depth)),
        }
    }

    fn subquery_condition(&mut self, scopes: Scopes, depth: usize) -> String {
        let not = self.pick(&["", "NOT "]);
        let list = self.random.pick(&["*", "1", "k"]);
        let from = self.from(depth);
        format!("{not}EXISTS (SELECT {list} FROM {}{})", from.sql, self.filter(&from, scopes, depth))
    }

    /// A subquery with at most one row.
    fn scalar(&mut self, kind: Kind, scopes: Scopes, depth: usize) -> String {
        let from = self.from(depth);
        let filter = self.filter(&from, scopes, depth);
        let inner = [&[from.names.clone()], scopes].concat();
        if self.below(5) == 0 {
            // The order leaves no doubt which row is the first one.
            let value = self.value(kind, &inner, depth);
            let keys = from.names.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>().join(", ");
            let (direction, offset) = (self.pick(&["", " DESC"]), self.pick(&["", "", " OFFSET 2"]));
            return format!("(SELECT {value} FROM {}{filter} ORDER BY 1{direction}, {keys} LIMIT 1{offset})", from.sql);
        }
        let aggregate = match kind {
            Kind::Number => self.pick(&["sum", "min", "max", "count", "count DISTINCT"]),
            _ => self.pick(&["min", "max"]),
        };
        let argument = self.value(kind, &inner, depth);
        let aggregate = match aggregate {
            "count DISTINCT" => format!("count(DISTINCT {argument})"),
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
    fn from(&mut self, depth: usize) -> From {
        let mut first = self.table(depth);
        if self.below(4) == 0 {
            let other = self.table(depth / 2);
            let key = |from: &From| from.names.iter().find(|(_, kind)| *kind == Kind::Number).expect("there's always a number").0.clone();
            first.sql = format!("{} JOIN {} ON {} = {}", first.sql, other.sql, key(&first), key(&other));
            first.names.extend(other.names);
        }
        first
    }

    fn table(&mut self, depth: usize) -> From {
        let alias = self.alias();
        if depth == 0 || self.below(3) > 0 {
            let table = self.pick(&TABLES);
            return From { sql: format!("{table} AS {alias}"), names: COLUMNS.iter().map(|(name, kind)| (format!("{alias}.{name}"), *kind)).collect() };
        }
        let (sql, kinds) = self.rows(&[], depth - 1);
        // The first one has to be a number, to join with.
        let names = kinds.iter().enumerate().map(|(i, kind)| (format!("{alias}.c{i}"), *kind)).collect();
        let list = (0..kinds.len()).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
        From { sql: format!("({sql}) AS {alias} ({list})"), names }
    }

    fn filter(&mut self, from: &From, scopes: Scopes, depth: usize) -> String {
        let inner = [&[from.names.clone()], scopes].concat();
        match self.below(3) {
            0 => String::new(),
            _ => format!(" WHERE {}", self.condition(&inner, depth)),
        }
    }

    /// A query with any number of rows, and the kinds of its columns. The first one is always a number.
    fn rows(&mut self, scopes: Scopes, depth: usize) -> (String, Vec<Kind>) {
        let from = self.from(depth);
        let filter = self.filter(&from, scopes, depth);
        let inner = [&[from.names.clone()], scopes].concat();
        let mut kinds = vec![Kind::Number];
        kinds.extend((0..self.below(3)).map(|_| self.kind()));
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
                let groups = [&[of_groups], scopes].concat();
                let list: Vec<String> = kinds.iter().map(|kind| self.of_groups(*kind, &groups, depth)).collect();
                let having = if self.below(3) == 0 { format!(" HAVING {}", self.condition_of_groups(&groups, depth)) } else { String::new() };
                (list, format!(" GROUP BY {}{having}", keys.into_iter().map(|(key, _)| key).collect::<Vec<_>>().join(", ")))
            }
            _ => (kinds.iter().map(|kind| self.value(*kind, &inner, depth)).collect(), String::new()),
        };
        let distinct = self.pick(&["", "", "DISTINCT "]);
        let mut end = String::new();
        if self.below(4) == 0 {
            let keys = (1..=list.len()).map(|i| format!("{i}{}", self.pick(&["", " DESC", " NULLS FIRST"]))).collect::<Vec<_>>().join(", ");
            end = format!(" ORDER BY {keys}{}{}", self.pick(&["", " LIMIT 1", " LIMIT 7"]), self.pick(&["", "", " OFFSET 1"]));
        }
        (format!("SELECT {distinct}{} FROM {}{filter}{rest}{end}", list.join(", "), from.sql), kinds)
    }

    /// Something about groups: only their keys and aggregates, and never a part of one.
    fn of_groups(&mut self, kind: Kind, groups: Scopes, depth: usize) -> String {
        if depth > 0 && self.below(4) == 0 {
            return self.scalar(kind, &groups[1..], depth - 1);
        }
        self.column(kind, groups).unwrap_or_else(|| self.constant(kind))
    }

    fn condition_of_groups(&mut self, groups: Scopes, depth: usize) -> String {
        if depth > 0 && self.below(4) == 0 {
            return self.subquery_condition(&groups[1..], depth - 1);
        }
        format!("{} {} {}", self.of_groups(Kind::Number, groups, depth), self.pick(&["<", ">=", "<>"]), self.of_groups(Kind::Number, groups, depth))
    }

    /// A whole query, sometimes with names from `WITH`.
    fn statement(&mut self, depth: usize) -> String {
        if self.below(5) > 0 {
            return self.rows(&[], depth).0;
        }
        let (named, kinds) = self.rows(&[], depth);
        let list = (0..kinds.len()).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
        let around = match self.below(4) {
            0 => format!("SELECT * FROM q WHERE c0 >= (SELECT {}(c0) FROM q)", self.pick(&["min", "avg", "max"])),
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
}

/// How queries did.
#[derive(Default)]
struct Outcome {
    /// Those that both can run, or that fail in both.
    same: usize,
    /// How many aren't supported although DuckDB can run them, by the reason, and the shortest one.
    unsupported: BTreeMap<String, (usize, String)>,
    only_fails_in_duckdb: usize,
    /// What's wrong with each of the others.
    wrong: Vec<String>,
}

/// Runs queries on all engines, and compares them with DuckDB.
fn compare(setup: &str, engines: &[Engine], queries: &[String], outcome: &mut Outcome) {
    for (query, expected) in queries.iter().zip(results(setup, queries)) {
        for engine in engines {
            match (&expected, engine.query(query)) {
                (Ok(_), Err(runtime::Error::Compiler(compiler::Error::Unsupported(reason)))) => {
                    let (count, shortest) = outcome.unsupported.entry(reason).or_insert((0, query.clone()));
                    *count += 1;
                    if query.len() < shortest.len() {
                        *shortest = query.clone();
                    }
                }
                (Ok(rows), ours) => match catch_unwind(AssertUnwindSafe(|| check(query, ours, rows))) {
                    Ok(()) => outcome.same += 1,
                    Err(error) => outcome.wrong.push(error.downcast_ref::<String>().cloned().unwrap_or_default()),
                },
                (Err(theirs), Ok(_)) => {
                    println!("{query}\n-- only fails in DuckDB: {theirs}");
                    outcome.only_fails_in_duckdb += 1;
                }
                (Err(_), Err(_)) => outcome.same += 1,
            }
        }
    }
}

/// For looking at a single query, with the tables of `SUBQUERY_SEED`: prints our rows and DuckDB's for each of the lines in
/// `SUBQUERY_SQL`.
#[test]
#[ignore]
fn try_queries() {
    let seed = std::env::var("SUBQUERY_SEED").map_or(1, |seed| seed.parse().unwrap());
    let queries: Vec<String> = std::env::var("SUBQUERY_SQL").unwrap().lines().map(String::from).collect();
    let tables = random_tables(&mut Random(seed));
    let directory = Directory::new("subqueries-try");
    let setup: String = TABLES.iter().zip(&tables).map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let mut engine = engine();
    TABLES.iter().zip(&tables).for_each(|(name, columns)| engine.add(*name, table(columns)));
    for (query, expected) in queries.iter().zip(results(&setup, &queries)) {
        let sorted = |mut rows: Vec<Row>| {
            rows.sort();
            rows.iter().take(20).map(|row| row.iter().map(|cell| format!("{cell:?} ")).collect::<String>() + "\n").collect::<String>()
        };
        println!("-- {query}\n{}\n-- DuckDB\n{}", engine.query(query).map_or_else(|error| error.to_string(), |result| sorted(cells(&result))), expected.map_or_else(|error| error, sorted));
    }
}

/// `SUBQUERY_SEED` and `SUBQUERY_SETS` are for longer hunts.
fn random_subqueries(correlated: Correlated) {
    let number = |name: &str, usual: u64| std::env::var(name).map_or(usual, |value| value.parse().unwrap());
    let (seed, sets) = (number("SUBQUERY_SEED", 1), number("SUBQUERY_SETS", 6));
    let mut outcome = Outcome::default();
    for seed in seed..seed + sets {
        let mut random = Random(seed);
        let tables = random_tables(&mut random);
        let directory = Directory::new(&format!("subqueries-test-{correlated:?}-{seed}"));
        let setup: String = TABLES.iter().zip(&tables).map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        let mut engines = vec![engine(), Engine::new(Options { threads: 1, ..Default::default() })];
        for engine in &mut engines {
            TABLES.iter().zip(&tables).for_each(|(name, columns)| engine.add(*name, table(columns)));
        }
        let queries: Vec<String> = (0..100).map(|i| Generator { random: &mut random, correlated, aliases: 0 }.statement(i % 6)).collect();
        println!("seed {seed}");
        compare(&setup, &engines, &queries, &mut outcome);
    }
    let Outcome { same, unsupported, only_fails_in_duckdb, wrong } = outcome;
    println!("{same} are the same, {only_fails_in_duckdb} only fail in DuckDB, and these aren't supported: {unsupported:#?}");
    let shortest = wrong.iter().min_by_key(|error| error.len());
    assert!(shortest.is_none(), "{} are wrong, such as {}", wrong.len(), shortest.unwrap());
    assert!(same > 10 * only_fails_in_duckdb, "too many of them fail in DuckDB");
}

#[test]
fn random_subqueries_on_their_own() {
    random_subqueries(Correlated::Never);
}
