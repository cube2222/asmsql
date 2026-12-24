//! Columns of ClickBench and TPC-H files. See `poc/README.md` for how to get them.

use crate::common::*;
use runtime::{Column, Type};
use std::path::Path;

/// Runs queries on every column of a table that we can read, with constants that occur in the data.
fn compare(files: &[&str], per_column: usize) {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data");
    let paths: Vec<_> = files.iter().map(|f| data.join(f)).collect();
    let mut engine = engine();
    let table = engine.open(&paths).unwrap();
    let schema = table.schema();

    let list: Vec<String> = paths.iter().map(|p| format!("'{}'", p.display())).collect();
    let view = format!("CREATE VIEW t AS SELECT * FROM read_parquet([{}], binary_as_string = true);\n", list.join(", "));
    // The numbers that we store for values.
    let number = |c: &Column| match c.ty {
        Type::Date => format!("{} - DATE '1970-01-01'", c.name),
        Type::Decimal { scale, .. } => format!("({} * 1{:0<2$})::BIGINT", c.name, "", scale as usize),
        // So that no string looks like a number.
        Type::Text => format!("'x' || hex({})", c.name),
        _ => c.name.clone(),
    };
    let numbers: Vec<String> = schema.columns.iter().map(number).collect();
    let row = |n| format!("SELECT {} FROM t LIMIT 1 OFFSET {}", numbers.join(", "), n * 7919);
    let sample = expected(&view, &(0..20).map(row).collect::<Vec<_>>());
    let columns: Vec<TestColumn> = schema
        .columns
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let cells = sample.iter().map(|row| row[0][i].as_ref());
            if c.ty != Type::Text {
                return TestColumn::new(c.name, c.ty, cells.map(|cell| cell.map(Cell::number)).collect(), c.nullable);
            }
            let text = |cell: &Cell| {
                let Cell::Text(hex) = cell else { panic!("{cell:?} is not text") };
                let bytes = (1..hex.len()).step_by(2).map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap()).collect();
                String::from_utf8(bytes).unwrap()
            };
            let values = (0..sample.len()).map(|row| sample[row][0][i].is_some().then_some(row as i64)).collect();
            TestColumn { texts: cells.map(|cell| cell.map_or(String::new(), text)).collect(), ..TestColumn::new(c.name, c.ty, values, c.nullable) }
        })
        .collect();
    let mut queries = queries(&columns, "t", per_column, 1);
    // Fewer of these, and none with very large results, which would take several GB of memory here.
    let grouped: Vec<String> = grouping_queries(&columns, "t", 1, 1).into_iter().step_by(per_column).collect();
    let counts = expected(&view, &grouped.iter().map(|query| format!("SELECT count(*) FROM ({query})")).collect::<Vec<_>>());
    let is_small = |count: &[Row]| matches!(count[0][0], Some(Cell::Number(..=1_000_000)));
    queries.extend(grouped.into_iter().zip(&counts).filter(|(_, count)| is_small(count)).map(|(query, _)| query));
    let first = first_rows(&columns, "t", 15, 1);
    let expected_first = expected_in_order(&view, &first);
    engine.add("t", table);
    // Only a few at once, because some results have millions of strings.
    let batches = std::sync::Mutex::new(queries.chunks(8));
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                while let Some(batch) = { batches.lock().unwrap().next() } {
                    let expected = expected(&view, batch);
                    batch.iter().zip(&expected).for_each(|(query, expected)| check(query, engine.query(query), expected));
                }
            });
        }
    });
    for (query, expected) in first.iter().zip(&expected_first) {
        check_rows("real files", query, engine.query(&query.sql), expected);
    }
    println!("{} queries over {} columns of {files:?}", queries.len(), columns.len());
}

#[test]
fn clickbench() {
    compare(&["hits/hits_0.parquet", "hits/hits_50.parquet"], 2);
}

#[test]
fn tpch() {
    for writer in ["duckdb", "pyarrow"] {
        compare(&[&format!("tpch/lineitem_{writer}.parquet")], 4);
        compare(&[&format!("tpch/orders_{writer}.parquet")], 4);
    }
}

/// Q6, and the sums of Q1, which are groups of strings there.
#[test]
fn tpch_queries() {
    let charge = "l_extendedprice * (1 - l_discount)";
    let queries = [
        "SELECT sum(l_extendedprice * l_discount) AS revenue FROM t WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1994-01-01' + INTERVAL '1' YEAR AND l_discount BETWEEN 0.06 - 0.01 AND 0.06 + 0.01 AND l_quantity < 24".to_string(),
        format!("SELECT l_linenumber, sum(l_quantity), sum({charge}), sum({charge} * (1 + l_tax)), avg(l_quantity), avg(l_discount), min(l_shipdate), count(*) FROM t WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL '90' DAY GROUP BY l_linenumber"),
        "SELECT l_shipdate, l_receiptdate - l_shipdate, max(l_extendedprice), count(*) FROM t WHERE l_receiptdate > l_commitdate GROUP BY l_shipdate, l_receiptdate - l_shipdate".into(),
    ];
    for writer in ["duckdb", "pyarrow"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../local/data/tpch/lineitem_{writer}.parquet"));
        let mut engine = engine();
        engine.add("t", engine.open(&[&path]).unwrap());
        let expected = expected(&format!("CREATE VIEW t AS SELECT * FROM '{}';\n", path.display()), &queries);
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("{query} -- {writer}"), engine.query(query), expected);
        }
    }
}

/// The queries of ClickBench that need nothing but what we support. Those with a limit don't say which of the rows with
/// the same count they want.
#[test]
fn clickbench_queries() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().unwrap();
    let widths: Vec<String> = (0..90).map(|i| format!("SUM(ResolutionWidth + {i})")).collect();
    let days = "CAST(EventDate AS DATE) >= '2013-07-01' AND CAST(EventDate AS DATE) <= '2013-07-31' AND IsRefresh = 0";
    let queries = [
        "SELECT COUNT(*) FROM hits".to_string(),
        "SELECT COUNT(*) FROM hits WHERE AdvEngineID <> 0".into(),
        "SELECT SUM(AdvEngineID), COUNT(*), AVG(ResolutionWidth) FROM hits".into(),
        "SELECT AVG(UserID) FROM hits".into(),
        "SELECT MIN(CAST(EventDate AS DATE)), MAX(CAST(EventDate AS DATE)) FROM hits".into(),
        "SELECT UserID FROM hits WHERE UserID = 435090932899640449".into(),
        format!("SELECT {} FROM hits", widths.join(", ")),
    ];
    let sorted = |outputs: usize, columns: &str, rest: String, limit: Option<usize>, offset: usize| {
        let end = limit.map_or(String::new(), |limit| format!(" LIMIT {limit} OFFSET {offset}"));
        RowQuery {
            sql: format!("SELECT {columns} FROM hits {rest} ORDER BY COUNT(*) DESC{end}"),
            all: to_dates(&format!("SELECT {columns}, false, COUNT(*) FROM hits {rest} ORDER BY COUNT(*) DESC")),
            outputs, sorts: true, grouped: true, offset, limit,
        }
    };
    let sorted = [
        sorted(2, "AdvEngineID, COUNT(*)", "WHERE AdvEngineID <> 0 GROUP BY AdvEngineID".into(), None, 0),
        sorted(2, "UserID, COUNT(*)", "GROUP BY UserID".into(), Some(10), 0),
        sorted(5, "WatchID, ClientIP, COUNT(*) AS c, SUM(IsRefresh), AVG(ResolutionWidth)", "GROUP BY WatchID, ClientIP".into(), Some(10), 0),
        sorted(5, "ClientIP, ClientIP - 1, ClientIP - 2, ClientIP - 3, COUNT(*) AS c", "GROUP BY ClientIP, ClientIP - 1, ClientIP - 2, ClientIP - 3".into(), Some(10), 0),
        sorted(3, "URLHash, CAST(EventDate AS DATE), COUNT(*) AS PageViews", format!("WHERE CounterID = 62 AND {days} AND TraficSourceID IN (-1, 6) AND RefererHash = 3594120000172545465 GROUP BY URLHash, CAST(EventDate AS DATE)"), Some(10), 100),
        sorted(3, "WindowClientWidth, WindowClientHeight, COUNT(*) AS PageViews", format!("WHERE CounterID = 62 AND {days} AND DontCountHits = 0 AND URLHash = 2868770270353813622 GROUP BY WindowClientWidth, WindowClientHeight"), Some(10), 10_000),
    ];
    let path = data.join("hits/hits_0.parquet");
    let mut engine = engine();
    engine.add("hits", engine.open(&[&path]).unwrap());
    let view = format!("CREATE VIEW hits AS SELECT * FROM '{}';\n", path.display());
    let expected = expected(&view, &queries.iter().map(|sql| to_dates(sql)).collect::<Vec<_>>());
    for (query, expected) in queries.iter().zip(&expected) {
        check(query, engine.query(query), expected);
    }
    for (query, expected) in sorted.iter().zip(&expected_in_order(&view, &sorted)) {
        check_rows("ClickBench", query, engine.query(&query.sql), expected);
    }
}

/// DuckDB doesn't convert numbers to dates.
fn to_dates(sql: &str) -> String {
    sql.replace("CAST(EventDate AS DATE)", "(DATE '1970-01-01' + EventDate::INTEGER)")
}
