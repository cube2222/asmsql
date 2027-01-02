//! Joins that SQL has no words for, but subqueries turn into: whether there's a match as a value, `IN` with nulls, and at most one match.
//! They're compared with going through all pairs of rows.

#[path = "../../tests/queries/orders.rs"]
mod orders;

use crate::{Cancel, Engine, Error, JoinOptions, JoinRule, MemoryColumn, MemoryTable, Options, Table, Type, Value, limit::QueryMemory, program::Execution};
use compiler::{Comparison, Expr, JoinInput, JoinKind, JoinTree, Known, Plan, Program, Query};
use std::sync::Arc;

/// A key, another value, and the number of the row.
type Row = (Option<i64>, Option<i64>, i64);

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        (random::next(&mut self.0) % n as u64) as usize
    }

    fn rows(&mut self, has_nulls: bool) -> Vec<Row> {
        let (count, different) = ([0, 1, 5, 30, 3000][self.below(5)], [2, 6, 400][self.below(3)]);
        let value = |random: &mut Random| (!has_nulls || random.below(6) > 0).then(|| random.below(different) as i64);
        (0..count).map(|row| (value(self), value(self), row)).collect()
    }
}

fn table(rows: &[Row]) -> Table {
    let column = |value: fn(&Row) -> Option<i64>| MemoryColumn::nullable(Type::Int64, &rows.iter().map(value).collect::<Vec<_>>());
    MemoryTable::new(vec![("k".into(), column(|row| row.0)), ("x".into(), column(|row| row.1)), ("v".into(), column(|row| Some(row.2)))]).into()
}

/// Conditions in SQL, and what they are for a pair of rows.
type Condition = (&'static str, fn(&Row, &Row) -> bool);

const CONDITIONS: [Condition; 9] = [
    ("a.k = b.k", |a, b| a.0.is_some() && a.0 == b.0),
    ("a.k = b.k AND a.v < b.v", |a, b| a.0.is_some() && a.0 == b.0 && a.2 < b.2),
    ("a.k = b.k AND a.x < b.v", |a, b| a.0.is_some() && a.0 == b.0 && a.1.is_some_and(|x| x < b.2)),
    ("a.k = b.k AND b.x BETWEEN a.x - 1 AND a.x + 2", |a, b| a.0.is_some() && a.0 == b.0 && a.1.zip(b.1).is_some_and(|(a, b)| (a - 1..=a + 2).contains(&b))),
    ("a.k = b.k AND a.v <> b.v AND b.v % 2 = 0", |a, b| a.0.is_some() && a.0 == b.0 && a.2 != b.2 && b.2 % 2 == 0),
    ("a.v < b.v", |a, b| a.2 < b.2),
    ("a.v % 3 = 0", |a, _| a.2 % 3 == 0),
    ("(a.k = b.k OR (a.k IS NULL AND b.k IS NULL))", |a, b| a.0 == b.0),
    ("a.x BETWEEN b.x AND b.k", |a, b| a.1.is_some() && b.1.is_some() && b.0.is_some() && b.1 <= a.1 && a.1 <= b.0),
];

/// Like an `OR` of these: true, false or null.
fn any(values: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    values.fold(Some(false), |any, value| match (any, value) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (None, _) | (_, None) => None,
        _ => Some(false),
    })
}

fn rules(seed: u64) -> Vec<JoinRule> {
    let mut rules = vec![JoinOptions::default().rule];
    rules.extend((0..3).map(orders::with_last));
    rules.extend((0..3).map(|i| orders::random_rule(seed + i)));
    rules
}

/// The rows of a plan in all kinds of orders, which have to be the same.
fn run(plan: &Plan, tables: &[&[Row]], seed: u64) -> Result<Vec<Vec<Option<i64>>>, String> {
    let tables: Vec<Arc<Table>> = tables.iter().map(|rows| Arc::new(table(rows))).collect();
    let Plan::Project { columns, .. } = plan else { panic!("it ends with the columns") };
    let count = columns.len();
    let results = rules(seed).into_iter().enumerate().map(|(i, rule)| {
        let joins = JoinOptions { rule, always_sorts: i % 2 == 1, ..Default::default() };
        let engine = Engine::new(Options { threads: 3, joins, ..Default::default() });
        let query = Query::new(plan.clone(), vec![String::new(); count]);
        let front_end = |_: &Known| Ok(Program { queries: vec![query.clone()], root: 0, first: vec![], has_intervals: false });
        let memory = QueryMemory::new(1 << 30);
        let (rows, _) = Execution::new(&engine, &tables, &memory).run_program(&front_end, &vec![String::new(); tables.len()], &Cancel::new()).map_err(|error| error.to_string())?;
        let value = |value: Option<Value>| value.map(|value| match value {
            Value::Integer(number) => number,
            Value::Boolean(value) => value as i64,
            other => panic!("{other}"),
        });
        let mut rows: Vec<Vec<Option<i64>>> = rows.iter().map(|row| row.map(value).collect()).collect();
        rows.sort();
        Ok(rows)
    });
    let results: Vec<Result<_, String>> = results.collect();
    results.iter().enumerate().for_each(|(i, result)| assert_eq!(result, &results[0], "order {i}"));
    results.into_iter().next().unwrap()
}

/// `SELECT a.v FROM a ...` with other kinds of joins. The tables are `a`, `b` and `c`.
fn plan(joins: &str, tables: &[&[Row]], change: impl FnOnce(Vec<JoinInput>, JoinTree) -> (Vec<JoinInput>, JoinTree, Vec<Expr>)) -> Plan {
    // Without any rows, there might be no join.
    let schema = |name: &str| {
        let mut schema = table(tables[(name.as_bytes()[0] - b'a') as usize]).schema();
        schema.facts.most_rows = schema.facts.most_rows.max(1);
        Ok::<_, compiler::Error>(schema)
    };
    let mut query = compiler::parse(&format!("SELECT a.v FROM a {joins}"), schema).unwrap();
    let Plan::Join { inputs, tree } = query.plan.source_mut() else { panic!("it has a join") };
    let (new_inputs, new_tree, more) = change(inputs.clone(), tree.clone());
    (*inputs, *tree) = (new_inputs, new_tree);
    let Plan::Project { columns, .. } = &mut query.plan else { panic!("it ends with the columns") };
    columns.extend(more);
    query.plan
}

fn with_kind(tree: JoinTree, new: JoinKind) -> JoinTree {
    let JoinTree::Other { left, right, on, .. } = tree else { panic!("it's a semi join") };
    JoinTree::Other { kind: new, left, right, on }
}

/// How many columns each table has: three of its own, and the number of the row.
const COLUMNS: usize = 4;

/// A column of `b`.
fn of_b(number: usize) -> Expr {
    Expr::column(COLUMNS + number, Type::Int64)
}

/// The column of a mark, after those of all tables.
fn mark_after(tables: usize, number: usize) -> Expr {
    Expr::column(tables * COLUMNS + number, Type::Boolean)
}

fn mark() -> Expr {
    mark_after(2, 0)
}

#[test]
fn marks_and_in() {
    let mut random = Random(1);
    let (mut nulls, mut found) = (0, 0);
    for round in 0..150 {
        let has_nulls = round % 3 > 0;
        let (a, b) = (random.rows(has_nulls), random.rows(has_nulls));
        let (on, matches) = CONDITIONS[random.below(CONDITIONS.len())];
        if a.len() * b.len() > 100_000 && !on.starts_with("a.k = b.k") {
            continue;
        }
        let is_in = random.below(2) == 0;
        let is_same = |a: &Row, b: &Row| Some(a.1? == b.1?);
        let value = |row: &Row| any(b.iter().filter(|other| matches(row, other)).map(|other| if is_in { is_same(row, other) } else { Some(true) }));
        let kind = if is_in { JoinKind::In(2, Expr::compare(Comparison::Eq, Expr::column(1, Type::Int64), of_b(1))) } else { JoinKind::Mark(2) };
        // As a value, as a condition, the opposite, and as a part of one.
        let conditions: [(Option<Expr>, fn(Option<bool>, &Row) -> bool); 4] = [
            (None, |_, _| true),
            (Some(mark()), |mark, _| mark == Some(true)),
            (Some(mark().negated()), |mark, _| mark == Some(false)),
            (Some(mark().negated().or(Expr::compare(Comparison::Lt, Expr::column(2, Type::Int64), Expr::constant(3, Type::Int64)))), |mark, row| mark == Some(false) || row.2 < 3),
        ];
        for (condition, passes) in conditions {
            let with_mark = condition.is_none() || random.below(2) == 0;
            let plan = plan(&format!("SEMI JOIN b ON {on}"), &[&a, &b], |mut inputs, tree| {
                inputs.push(JoinInput::Match);
                let tree = with_kind(tree, kind.clone());
                let tree = match condition.clone() {
                    Some(condition) => tree.filtered(condition),
                    None => tree,
                };
                (inputs, tree, if with_mark { vec![mark()] } else { vec![] })
            });
            let expected = a.iter().map(|row| (row, value(row))).filter(|(row, mark)| passes(*mark, row));
            let expected: Vec<Vec<Option<i64>>> = expected.map(|(row, mark)| [Some(row.2)].into_iter().chain(with_mark.then_some(mark.map(i64::from))).collect()).collect();
            nulls += a.iter().filter(|row| value(row).is_none()).count();
            found += expected.len();
            assert_eq!(run(&plan, &[&a, &b], round).unwrap(), expected, "{on}, in: {is_in}, {condition:?}, {} and {} rows", a.len(), b.len());
        }
    }
    assert!(nulls > 100 && found > 1000, "{nulls} {found}");
}

/// Two of them look for the same rows of a stored table, and often by the same key. Only some have a condition about a range next to that,
/// which can be null for rows that the other one still has to find.
#[test]
fn several_marks() {
    let mut random = Random(3);
    let mut found = [0, 0];
    for round in 0..150 {
        let [a, b, c] = [0; 3].map(|_| random.rows(round % 4 > 0));
        let conditions = [0; 2].map(|_| CONDITIONS[random.below(CONDITIONS.len())]);
        if conditions.iter().zip([&b, &c]).any(|((on, _), other)| a.len() * other.len() > 100_000 && !on.starts_with("a.k = b.k")) {
            continue;
        }
        let [on_b, on_c] = conditions.map(|(on, _)| on);
        let joins = format!("SEMI JOIN b ON {on_b} SEMI JOIN c ON {}", on_c.replace("b.", "c."));
        let marks = [0, 1].map(|number| mark_after(3, number));
        let plan = plan(&joins, &[&a, &b, &c], |mut inputs, tree| {
            inputs.extend([JoinInput::Match, JoinInput::Match]);
            let JoinTree::Other { left, right, on, .. } = tree else { panic!("it's a semi join") };
            let left = Box::new(with_kind(*left, JoinKind::Mark(3)));
            (inputs, JoinTree::Other { kind: JoinKind::Mark(4), left, right, on }, marks.to_vec())
        });
        let mark = |row: &Row, number: usize| [&b, &c][number].iter().any(|other| conditions[number].1(row, other));
        let expected: Vec<Vec<Option<i64>>> = a.iter().map(|row| vec![Some(row.2), Some(mark(row, 0) as i64), Some(mark(row, 1) as i64)]).collect();
        (0..2).for_each(|number| found[number] += a.iter().filter(|row| row.1.is_none() && mark(row, number)).count());
        assert_eq!(run(&plan, &[&a, &b, &c], round).unwrap(), expected, "{joins}, {}, {} and {} rows", a.len(), b.len(), c.len());
    }
    // Most of them come from the few tables with 3000 rows.
    assert!(found.iter().all(|found| *found > 0), "{found:?}");
}

#[test]
fn single_matches() {
    let mut random = Random(2);
    let (mut errors, mut others) = (0, 0);
    for round in 0..150 {
        let (a, b) = (random.rows(round % 3 > 0), random.rows(round % 3 > 0));
        let (on, matches) = CONDITIONS[random.below(CONDITIONS.len())];
        if a.len() * b.len() > 100_000 && !on.starts_with("a.k = b.k") {
            continue;
        }
        let plan = plan(&format!("SEMI JOIN b ON {on}"), &[&a, &b], |inputs, tree| (inputs, with_kind(tree, JoinKind::Single), vec![of_b(2)]));
        let all: Vec<Vec<i64>> = a.iter().map(|row| b.iter().filter(|other| matches(row, other)).map(|other| other.2).collect()).collect();
        let context = format!("{on}, {} and {} rows", a.len(), b.len());
        let result = run(&plan, &[&a, &b], round);
        if all.iter().any(|matches| matches.len() > 1) {
            errors += 1;
            assert_eq!(result.unwrap_err(), Error::from(compiler::Error::SeveralRows).to_string(), "{context}");
        } else {
            others += 1;
            let expected: Vec<Vec<Option<i64>>> = a.iter().zip(all).map(|(row, matches)| vec![Some(row.2), matches.first().copied()]).collect();
            assert_eq!(result.unwrap(), expected, "{context}");
        }
    }
    assert!(errors > 10 && others > 10, "{errors} {others}");
}
