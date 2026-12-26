//! Columns of ClickBench and TPC-H files. See `poc/README.md` for how to get them.

use crate::common::*;
use runtime::{Column, Schema, Type};
use std::path::Path;

/// Runs queries on every column of a table that we can read, with constants that occur in the data.
fn compare(files: &[&str], per_column: usize) {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data");
    let paths: Vec<_> = files.iter().map(|f| data.join(f)).collect();
    let mut engine = engine();
    let table = engine.open(&paths).unwrap();
    let Schema { facts, names, .. } = table.schema();

    let list: Vec<String> = paths.iter().map(|p| format!("'{}'", p.display())).collect();
    let view = format!("CREATE VIEW t AS SELECT * FROM read_parquet([{}], binary_as_string = true);\n", list.join(", "));
    // The numbers that we store for values.
    let number = |(name, c): (&String, &Column)| match c.ty {
        Type::Date => format!("{name} - DATE '1970-01-01'"),
        Type::Decimal { scale, .. } => format!("({name} * 1{:0<1$})::BIGINT", "", scale as usize),
        // So that no string looks like a number.
        Type::Text => format!("'x' || hex({name})"),
        _ => name.clone(),
    };
    let numbers: Vec<String> = names.iter().zip(&facts.columns).map(number).collect();
    let row = |n| format!("SELECT {} FROM t LIMIT 1 OFFSET {}", numbers.join(", "), n * 7919);
    let sample = expected(&view, &(0..20).map(row).collect::<Vec<_>>());
    let columns: Vec<TestColumn> = names
        .into_iter()
        .zip(facts.columns)
        .enumerate()
        .map(|(i, (name, c))| {
            let cells = sample.iter().map(|row| row[0][i].as_ref());
            if c.ty != Type::Text {
                return TestColumn::new(name, c.ty, cells.map(|cell| cell.map(Cell::number)).collect(), c.bounds.nullable);
            }
            let text = |cell: &Cell| {
                let Cell::Text(hex) = cell else { panic!("{cell:?} is not text") };
                let bytes = (1..hex.len()).step_by(2).map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap()).collect();
                String::from_utf8(bytes).unwrap()
            };
            let values = (0..sample.len()).map(|row| sample[row][0][i].is_some().then_some(row as i64)).collect();
            TestColumn { texts: cells.map(|cell| cell.map_or(String::new(), text)).collect(), ..TestColumn::new(name, c.ty, values, c.bounds.nullable) }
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

/// Q1 and Q6, and some more about the same columns.
#[test]
fn tpch_queries() {
    let charge = "l_extendedprice * (1 - l_discount)";
    let sums = format!("sum(l_quantity) AS sum_qty, sum(l_extendedprice), sum({charge}), sum({charge} * (1 + l_tax)), avg(l_quantity), avg(l_extendedprice), avg(l_discount), count(*)");
    let flags = "FROM t WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL '90' DAY GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus";
    let first = RowQuery {
        sql: format!("SELECT l_returnflag, l_linestatus, {sums} {flags}"),
        all: format!("SELECT l_returnflag, l_linestatus, {sums}, false, l_returnflag, l_linestatus {flags}"),
        outputs: 10, sorts: true, grouped: true, offset: 0, limit: None,
    };
    let queries = [
        "SELECT sum(l_extendedprice * l_discount) AS revenue FROM t WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1994-01-01' + INTERVAL '1' YEAR AND l_discount BETWEEN 0.06 - 0.01 AND 0.06 + 0.01 AND l_quantity < 24".to_string(),
        format!("SELECT l_linenumber, sum(l_quantity), sum({charge}), sum({charge} * (1 + l_tax)), avg(l_quantity), avg(l_discount), min(l_shipdate), count(*) FROM t WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL '90' DAY GROUP BY l_linenumber"),
        "SELECT l_shipdate, l_receiptdate - l_shipdate, max(l_extendedprice), count(*) FROM t WHERE l_receiptdate > l_commitdate GROUP BY l_shipdate, l_receiptdate - l_shipdate".into(),
    ];
    for writer in ["duckdb", "pyarrow"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../local/data/tpch/lineitem_{writer}.parquet"));
        let mut engine = engine();
        engine.add("t", engine.open(&[&path]).unwrap());
        let view = format!("CREATE VIEW t AS SELECT * FROM '{}';\n", path.display());
        let expected = expected(&view, &queries);
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("{query} -- {writer}"), engine.query(query), expected);
        }
        check_rows(writer, &first, engine.query(&first.sql), &expected_in_order(&view, std::slice::from_ref(&first))[0]);
    }
}

/// What Q7, Q8, Q9, Q12, Q14 and Q22 calculate, without their joins and subqueries.
#[test]
fn parts_of_tpch_queries() {
    let volume = "l_extendedprice * (1 - l_discount)";
    let queries = [
        ("lineitem", format!("SELECT extract(year FROM l_shipdate) AS l_year, sum({volume}) FROM t WHERE l_shipdate BETWEEN DATE '1995-01-01' AND DATE '1996-12-31' GROUP BY l_year")),
        ("lineitem", format!("SELECT extract(year FROM l_shipdate), sum(CASE WHEN l_shipmode = 'RAIL' THEN {volume} ELSE 0 END) / sum({volume}) AS share FROM t GROUP BY extract(year FROM l_shipdate)")),
        ("lineitem", format!("SELECT 100.00 * sum(CASE WHEN l_shipmode LIKE 'REG%' THEN {volume} ELSE 0 END) / sum({volume}) FROM t WHERE l_shipdate >= DATE '1995-09-01' AND l_shipdate < DATE '1995-09-01' + INTERVAL '1' MONTH")),
        ("lineitem", "SELECT date_trunc('quarter', l_shipdate) AS q, l_shipmode, count(*) FROM t WHERE l_receiptdate < l_shipdate + INTERVAL '1' WEEK AND extract(year FROM l_commitdate) = 1995 GROUP BY q, l_shipmode".into()),
        ("orders", "SELECT sum(CASE WHEN o_orderpriority = '1-URGENT' OR o_orderpriority = '2-HIGH' THEN 1 ELSE 0 END), sum(CASE WHEN o_orderpriority <> '1-URGENT' AND o_orderpriority <> '2-HIGH' THEN 1 ELSE 0 END) FROM t".into()),
        ("orders", "SELECT substring(o_clerk FROM 14 FOR 2) AS code, count(*), sum(o_totalprice) FROM t WHERE substring(o_clerk FROM 14 FOR 2) IN ('13', '31', '23', '29', '30', '18', '17') GROUP BY code".into()),
        ("orders", "SELECT CASE extract(month FROM o_orderdate) WHEN 1 THEN substring(o_comment, 1, 20) WHEN 2 THEN 'February' END AS x, count(*) FROM t WHERE o_orderkey < 100000 GROUP BY x".into()),
    ];
    for writer in ["duckdb", "pyarrow"] {
        for (table, query) in &queries {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../local/data/tpch/{table}_{writer}.parquet"));
            let mut engine = engine();
            engine.add("t", engine.open(&[&path]).unwrap());
            let view = format!("CREATE VIEW t AS SELECT * FROM '{}';\n", path.display());
            check(&format!("{query} -- {writer}"), engine.query(query), &expected(&view, std::slice::from_ref(query))[0]);
        }
    }
}

/// The queries of ClickBench. Those with a limit don't say which of the rows with the same count they want.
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
        "SELECT COUNT(DISTINCT UserID) FROM hits".into(),
        "SELECT COUNT(DISTINCT SearchPhrase) FROM hits".into(),
        "SELECT MIN(CAST(EventDate AS DATE)), MAX(CAST(EventDate AS DATE)) FROM hits".into(),
        "SELECT UserID FROM hits WHERE UserID = 435090932899640449".into(),
        format!("SELECT {} FROM hits", widths.join(", ")),
    ];
    let host = "regexp_replace(Referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1')";
    let source = "CASE WHEN (SearchEngineID = 0 AND AdvEngineID = 0) THEN Referer ELSE '' END";
    let minute = "date_trunc('minute', epoch_ms(EventTime * 1000))";
    let users = "COUNT(DISTINCT UserID) DESC";
    let sorted_by = |outputs: usize, columns: &str, rest: String, key: &str, limit: Option<usize>, offset: usize| {
        let end = limit.map_or(String::new(), |limit| format!(" LIMIT {limit} OFFSET {offset}"));
        let keys = key.trim_end_matches(" DESC");
        RowQuery {
            sql: format!("SELECT {columns} FROM hits {rest} ORDER BY {key}{end}"),
            all: to_dates(&format!("SELECT {columns}, false, {keys} FROM hits {rest} ORDER BY {key}")),
            outputs, sorts: true, grouped: rest.contains("GROUP BY"), offset, limit,
        }
    };
    let sorted = |outputs: usize, columns: &str, rest: String, limit: Option<usize>, offset: usize| sorted_by(outputs, columns, rest, "COUNT(*) DESC", limit, offset);
    let sorted = [
        sorted(2, "AdvEngineID, COUNT(*)", "WHERE AdvEngineID <> 0 GROUP BY AdvEngineID".into(), None, 0),
        sorted(2, "UserID, COUNT(*)", "GROUP BY UserID".into(), Some(10), 0),
        sorted(5, "WatchID, ClientIP, COUNT(*) AS c, SUM(IsRefresh), AVG(ResolutionWidth)", "GROUP BY WatchID, ClientIP".into(), Some(10), 0),
        sorted(5, "ClientIP, ClientIP - 1, ClientIP - 2, ClientIP - 3, COUNT(*) AS c", "GROUP BY ClientIP, ClientIP - 1, ClientIP - 2, ClientIP - 3".into(), Some(10), 0),
        sorted(3, "URLHash, CAST(EventDate AS DATE), COUNT(*) AS PageViews", format!("WHERE CounterID = 62 AND {days} AND TraficSourceID IN (-1, 6) AND RefererHash = 3594120000172545465 GROUP BY URLHash, CAST(EventDate AS DATE)"), Some(10), 100),
        sorted(3, "WindowClientWidth, WindowClientHeight, COUNT(*) AS PageViews", format!("WHERE CounterID = 62 AND {days} AND DontCountHits = 0 AND URLHash = 2868770270353813622 GROUP BY WindowClientWidth, WindowClientHeight"), Some(10), 10_000),
        sorted(2, "SearchPhrase, COUNT(*) AS c", "WHERE SearchPhrase <> '' GROUP BY SearchPhrase".into(), Some(10), 0),
        sorted(3, "SearchEngineID, SearchPhrase, COUNT(*) AS c", "WHERE SearchPhrase <> '' GROUP BY SearchEngineID, SearchPhrase".into(), Some(10), 0),
        sorted(3, "UserID, SearchPhrase, COUNT(*)", "GROUP BY UserID, SearchPhrase".into(), Some(10), 0),
        sorted(3, "SearchPhrase, MIN(URL), COUNT(*) AS c", "WHERE URL LIKE '%google%' AND SearchPhrase <> '' GROUP BY SearchPhrase".into(), Some(10), 0),
        sorted_by(4, "URL, Title, UserID, EventTime", "WHERE URL LIKE '%google%'".into(), "EventTime", Some(10), 0),
        sorted_by(1, "SearchPhrase", "WHERE SearchPhrase <> ''".into(), "EventTime", Some(10), 0),
        sorted_by(1, "SearchPhrase", "WHERE SearchPhrase <> ''".into(), "SearchPhrase", Some(10), 0),
        sorted_by(1, "SearchPhrase", "WHERE SearchPhrase <> ''".into(), "EventTime, SearchPhrase", Some(10), 0),
        sorted_by(3, "CounterID, AVG(STRLEN(URL)) AS l, COUNT(*) AS c", "WHERE URL <> '' GROUP BY CounterID HAVING COUNT(*) > 10000".into(), "AVG(STRLEN(URL)) DESC", Some(25), 0),
        sorted(5, "SearchEngineID, ClientIP, COUNT(*) AS c, SUM(IsRefresh), AVG(ResolutionWidth)", "WHERE SearchPhrase <> '' GROUP BY SearchEngineID, ClientIP".into(), Some(10), 0),
        sorted(2, "URL, COUNT(*) AS c", "GROUP BY URL".into(), Some(10), 0),
        sorted(3, "1, URL, COUNT(*) AS c", "GROUP BY 1, URL".into(), Some(10), 0),
        sorted(2, "Title, COUNT(*) AS PageViews", format!("WHERE CounterID = 62 AND {days} AND DontCountHits = 0 AND Title <> '' GROUP BY Title"), Some(10), 0),
        sorted(2, "URL, COUNT(*) AS PageViews", format!("WHERE CounterID = 62 AND {days} AND IsLink <> 0 AND IsDownload = 0 GROUP BY URL"), Some(10), 1000),
        sorted(4, "UserID, extract(minute FROM epoch_ms(EventTime * 1000)) AS m, SearchPhrase, COUNT(*)", "GROUP BY UserID, extract(minute FROM epoch_ms(EventTime * 1000)), SearchPhrase".into(), Some(10), 0),
        sorted(6, &format!("TraficSourceID, SearchEngineID, AdvEngineID, {source} AS Src, URL AS Dst, COUNT(*) AS PageViews"), format!("WHERE CounterID = 62 AND {days} GROUP BY TraficSourceID, SearchEngineID, AdvEngineID, {source}, URL"), Some(10), 1000),
        sorted_by(2, &format!("{minute} AS M, COUNT(*) AS PageViews"), format!("WHERE CounterID = 62 AND {} AND DontCountHits = 0 GROUP BY {minute}", days.replace("07-01", "07-14").replace("07-31", "07-15")), minute, Some(10), 1000),
        sorted_by(4, &format!("{host} AS k, AVG(strlen(Referer)) AS l, COUNT(*) AS c, MIN(Referer)"), format!("WHERE Referer <> '' GROUP BY {host} HAVING COUNT(*) > 1000"), "AVG(strlen(Referer)) DESC", Some(25), 0),
        sorted_by(2, "RegionID, COUNT(DISTINCT UserID) AS u", "GROUP BY RegionID".into(), users, Some(10), 0),
        sorted(5, "RegionID, SUM(AdvEngineID), COUNT(*) AS c, AVG(ResolutionWidth), COUNT(DISTINCT UserID)", "GROUP BY RegionID".into(), Some(10), 0),
        sorted_by(2, "MobilePhoneModel, COUNT(DISTINCT UserID) AS u", "WHERE MobilePhoneModel <> '' GROUP BY MobilePhoneModel".into(), users, Some(10), 0),
        sorted_by(3, "MobilePhone, MobilePhoneModel, COUNT(DISTINCT UserID) AS u", "WHERE MobilePhoneModel <> '' GROUP BY MobilePhone, MobilePhoneModel".into(), users, Some(10), 0),
        sorted_by(2, "SearchPhrase, COUNT(DISTINCT UserID) AS u", "WHERE SearchPhrase <> '' GROUP BY SearchPhrase".into(), users, Some(10), 0),
        sorted(5, "SearchPhrase, MIN(URL), MIN(Title), COUNT(*) AS c, COUNT(DISTINCT UserID)", "WHERE Title LIKE '%Google%' AND URL NOT LIKE '%.google.%' AND SearchPhrase <> '' GROUP BY SearchPhrase".into(), Some(10), 0),
        // Not from there, but all of the strings have to be sorted.
        sorted_by(2, "URL, UserID", "WHERE RegionID = 229".into(), "URL", None, 0),
        sorted_by(2, "Title, COUNT(*)", "GROUP BY Title".into(), "Title DESC", Some(5000), 100),
    ];
    let path = data.join("hits/hits_0.parquet");
    let mut engine = engine();
    engine.add("hits", engine.open(&[&path]).unwrap());
    let view = format!("CREATE VIEW hits AS SELECT * FROM read_parquet('{}', binary_as_string = true);\n", path.display());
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
