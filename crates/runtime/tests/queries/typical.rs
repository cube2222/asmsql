//! Queries as people write them in tutorials, dashboards and forums: sessions, cohorts, running totals, the latest row for each key, and so on. They're in `typical/`, with one file for each
//! area, and with their results next to them. PostgreSQL or DuckDB returns the same for each of them, which `scripts/semantics/typical.py` has checked. It also stores the results of new ones.

use crate::common::{make_engine, options};
use runtime::{Cancel, Options, Zone};
use std::{fs::read_to_string, path::PathBuf};

const SEPARATOR: &str = "\n;\n";

/// Whether the order of the rows is certain.
fn is_sorted(sql: &str) -> bool {
    let mut depth = 0;
    let outer: String = sql.chars().filter(|char| {
        depth += (*char == '(') as i32 - (*char == ')') as i32;
        depth == 0
    }).collect();
    outer.to_uppercase().contains("ORDER BY")
}

/// With `TYPICAL=cohorts`, only one of the files.
#[test]
fn typical() {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/queries/typical");
    let only = std::env::var("TYPICAL").ok();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder).unwrap().map(|file| file.unwrap().path()).collect();
    files.sort();
    let name = |file: &PathBuf| file.file_stem().unwrap().to_str().unwrap().to_string();
    files.retain(|file| name(file) != "tables" && only.as_ref().is_none_or(|only| name(file) == *only));
    assert!(!files.is_empty(), "there's no such file");
    let tables = read_to_string(folder.join("tables.sql")).unwrap();
    let tables: Vec<(&str, &str)> = tables.split(SEPARATOR).map(|table| (table.split(' ').nth(2).expect("it's `CREATE VIEW name`"), table)).collect();
    let engines = [1, options().threads].map(|threads| make_engine(Options { threads, time_zone: Zone::utc(), ..options() }));
    let (mut wrong, mut count) = (vec![], 0);
    for file in files {
        for text in read_to_string(&file).unwrap().split(SEPARATOR) {
            let lines: Vec<&str> = text.trim_matches('\n').lines().collect();
            let is_comment = |line: &&str| line.starts_with("--");
            let end = lines.iter().rposition(|line| !is_comment(line)).expect("there's a query") + 1;
            let (sql, results) = (lines[..end].iter().filter(|line| !is_comment(line)).copied().collect::<Vec<_>>().join("\n"), &lines[end..]);
            assert!(!results.is_empty(), "`scripts/semantics/typical.py --write` has to store the result of {sql}");
            // Only those that the query could need.
            let views: String = tables.iter().filter(|(name, _)| sql.contains(name)).map(|(_, table)| format!("{table};\n")).collect();
            let mut expected: Vec<String> = results.iter().map(|line| line.trim_start_matches("--").trim_start().to_string()).collect();
            if !is_sorted(&sql) {
                expected[1..].sort();
            }
            for (number, engine) in engines.iter().enumerate() {
                let mut result = None;
                let ran = engine.run_all(&format!("{views}{sql}"), &Cancel::new(), |last| result = Some(last));
                let ours = ran.map(|()| {
                    let result = result.expect("it returns something");
                    let rows = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" | "));
                    let mut rows: Vec<String> = rows.map(|row| row.trim_start().to_string()).collect();
                    if !is_sorted(&sql) {
                        rows.sort();
                    }
                    [vec![result.names.join(" | ")], rows].concat()
                });
                match ours {
                    Ok(ours) if ours == expected => {}
                    Ok(ours) => wrong.push(format!("{}, {}: {sql}\nreturns\n{}\ninstead of\n{}", name(&file), ["one thread", "all threads"][number], ours.join("\n"), expected.join("\n"))),
                    Err(error) => wrong.push(format!("{}: {sql}\n{error}", name(&file))),
                }
            }
            count += 1;
        }
    }
    println!("{count} queries");
    assert!(wrong.is_empty(), "{} are wrong:\n\n{}", wrong.len(), wrong.join("\n\n"));
}
