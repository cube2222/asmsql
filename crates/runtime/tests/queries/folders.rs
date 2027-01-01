//! Columns from folders such as `year=2024/month=2/`, also for filters that keep some files closed.

use crate::common::{Directory, check, duckdb, expected, make_engine};
use runtime::{Engine, MemoryColumn, MemoryTable, Options};

fn engine() -> Engine {
    make_engine(Options { threads: 3, record: true, ..Options::default() })
}

/// How many files were opened, according to the record. `None` if that's all of them.
fn opened(engine: &Engine, sql: &str) -> Option<String> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let note = result.record.iter().find(|note| note.text.contains("going by their names"))?;
    Some(note.text.split(" files of").next().unwrap().trim_start_matches("only ").to_string())
}

/// The rows as text, and the names of the columns.
fn rows(engine: &Engine, sql: &str) -> (Vec<String>, Vec<String>) {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let rows = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" "));
    let rows = rows.collect();
    (result.names, rows)
}

const FORMATS: [&str; 3] = ["parquet", "csv", "json"];

/// 20,000 events of three years with 12 months each, and the same by city, by day and in several other ways.
fn events(name: &str) -> Directory {
    let directory = Directory::new(name);
    let root = directory.0.display();
    let rows = "SELECT i::INTEGER AS id, (i * 7919) % 1000 AS x, 'text ' || i % 13 AS s, 2022 + i % 3 AS year, 1 + (i // 3) * 7 % 12 AS month,
        [NULL, '', 'a/b', 'a=b', 'ż', 'x y', '100%', '7'][1 + i % 8] AS city, DATE '2024-02-27' + (i % 5)::INTEGER AS day, CASE WHEN i // 5 % 4 > 0 THEN i // 5 % 4 - 2 END AS n FROM range(20000) r(i)";
    let copy = |columns: &str, by: &str, format: &str, more: &str| format!("COPY (SELECT {columns} FROM events) TO '{root}/{format}/{by}' (FORMAT {format}, PARTITION_BY ({}){more});\n", by.replace('-', ", "));
    let copies = |format: &str| {
        let all = [copy("id, x, s, year, month", "year-month", format, ""), copy("id, x, city", "city", format, ""), copy("id, x, day, n", "day-n", format, "")];
        format!("{}{}", all.concat(), copy("id, year, x, n", "year-n", format, ", WRITE_PARTITION_COLUMNS true"))
    };
    FORMATS.iter().for_each(|format| std::fs::create_dir_all(directory.0.join(format)).unwrap());
    duckdb(&format!("CREATE TABLE events AS {rows};\n{}", FORMATS.map(copies).concat()));
    directory
}

/// The same as in DuckDB, which only has another order for the columns.
#[test]
fn as_columns() {
    let directory = events("folders");
    let engine = engine();
    for format in FORMATS {
        let path = |by: &str, folders: &str| format!("'{}/{format}/{by}/{folders}/*.{format}'", directory.0.display());
        let (months, cities, days, both) = (path("year-month", "*/*"), path("city", "*"), path("day-n", "*/*"), path("year-n", "*/*"));
        let queries = [
            format!("SELECT id, x, s, year, month FROM {months}"),
            format!("SELECT year, month FROM {months}"),
            format!("SELECT year, count(*), sum(x), min(month), max(month) FROM {months} GROUP BY year"),
            format!("SELECT year, month, count(*), min(s) FROM {months} GROUP BY year, month"),
            format!("SELECT count(*), sum(year), min(year), max(month), count(DISTINCT month) FROM {months}"),
            format!("SELECT min(year), max(month), count(year), count(*) FROM {months} WHERE year > 2022 AND month < 7"),
            format!("SELECT id, year * 100 + month AS m FROM {months} WHERE year * 100 + month BETWEEN 202211 AND 202302 AND x < 100"),
            format!("SELECT id FROM {months} WHERE make_date(year, month, 1) >= DATE '2024-10-01' AND x < 50"),
            format!("SELECT id, year, month FROM {months} ORDER BY year DESC, month, id LIMIT 20"),
            format!("SELECT id, year FROM {months} WHERE year = 2023 OR id < 10"),
            format!("SELECT id, month FROM {months} WHERE month IN (3, 5) AND year <> 2022 AND s = 'text 5'"),
            format!("SELECT sum(x) FROM {months} WHERE year = 2025"),
            format!("SELECT year, month, id FROM {months} QUALIFY row_number() OVER (PARTITION BY year, month ORDER BY id) = 1"),
            format!("SELECT a.id, b.year FROM {months} a JOIN {months} b ON a.id = b.id + 1 AND a.year > b.year WHERE a.x < 20"),
            format!("SELECT count(*), sum(x) FROM {months} JOIN (VALUES (2022, 3), (2024, 7), (2024, 13)) c(y, m) ON year = y AND month = m"),
            format!("SELECT y, count(*), sum(x) FROM {months} JOIN (SELECT 2020 + i AS y FROM range(4) r(i)) c ON year = y GROUP BY y"),
            format!("SELECT count(*) FROM {months} WHERE year = (SELECT max(year) FROM {months}) AND month IN (SELECT month FROM {months} WHERE id = 5)"),
            format!("SELECT id, city, length(city), upper(city) FROM {cities} WHERE x < 300"),
            format!("SELECT city, count(*), sum(x) FROM {cities} GROUP BY city"),
            format!("SELECT id FROM {cities} WHERE city IS NULL AND x < 30"),
            format!("SELECT count(*), count(city), min(city), max(city) FROM {cities}"),
            format!("SELECT id FROM {cities} WHERE city LIKE '%/%' OR city = '' AND x < 10"),
            format!("SELECT id FROM {cities} WHERE city = '7' AND x < 100"),
            format!("SELECT id, city FROM {cities} ORDER BY city NULLS FIRST, id LIMIT 7"),
            format!("SELECT id, city FROM {cities} ORDER BY city DESC NULLS LAST, id LIMIT 7"),
            format!("SELECT a.city, count(*) FROM {cities} a JOIN (VALUES ('ż'), ('a=b'), ('none')) c(name) ON a.city = c.name GROUP BY a.city"),
            format!("SELECT day, day + 1, n, count(*), sum(x) FROM {days} GROUP BY day, n"),
            format!("SELECT id, day, n FROM {days} WHERE day BETWEEN DATE '2024-02-28' AND DATE '2024-02-29' AND n < 0 AND x < 100"),
            format!("SELECT min(day), max(day), min(n), max(n), count(n), avg(n) FROM {days}"),
            format!("SELECT id, n FROM {days} WHERE n IS NULL AND day > DATE '2024-02-29' ORDER BY n, id LIMIT 5"),
            format!("SELECT id, n FROM {days} ORDER BY n DESC NULLS FIRST, day, id LIMIT 50"),
            format!("SELECT coalesce(n, 100), date_trunc('month', day), count(*) FROM {days} GROUP BY 1, 2"),
            format!("SELECT * FROM {both} WHERE x < 40"),
            format!("SELECT n, count(*), sum(year) FROM {both} WHERE year > 2022 GROUP BY n"),
        ];
        let expected = expected("", &queries);
        for (query, expected) in queries.iter().zip(expected) {
            check(query, engine.query(query), &expected);
        }
        // They come after the others, in the order of the path. If the files have them as well, they stay in their place.
        let names = |table: &str| rows(&engine, &format!("SELECT * FROM {table} LIMIT 1")).0;
        assert_eq!(names(&months), ["id", "x", "s", "year", "month"]);
        assert_eq!(names(&days), ["id", "x", "day", "n"]);
        assert_eq!(names(&both), ["id", "year", "x", "n"]);
        let described = rows(&engine, &format!("DESCRIBE SELECT year, day FROM {months}, {days}")).1;
        assert!(described[0].starts_with("year BIGINT") && described[1].starts_with("day DATE"), "{described:?}");
        // A path to one of the folders still has them.
        assert_eq!(rows(&engine, &format!("SELECT DISTINCT year, month, filename LIKE '%month=5%' FROM {}", path("year-month", "year=2023/month=5"))).1, ["2023 5 true"]);
        // Without them, there are only the columns of the files.
        let without = make_engine(Options { folders: false, ..Options::default() });
        assert_eq!(rows(&without, &format!("SELECT * FROM {months} LIMIT 1")).0, ["id", "x", "s"]);
        assert_eq!(rows(&without, &format!("SELECT count(*) FROM {both} WHERE year = 2023")).1, ["6667"]);
    }
}

/// What `COPY` has written with `PARTITION_BY` comes back as it was.
#[test]
fn written_and_read_again() {
    let texts = ["", "a/b", "a=b", "ż", "x y", "100%", "%20", "07", "7", "NULL", "null", "..", "a\nb", "2024-02-30", "'\"\\", "a longer text that doesn't fit into 12 bytes", "__HIVE"];
    let column: Vec<Option<&str>> = (0..600).map(|row| texts.get(row * 7 % 18).copied()).collect();
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&(0..600).collect::<Vec<_>>())), ("s".into(), MemoryColumn::text(&column))]));
    let directory = Directory::new("written-folders");
    let sorted = |sql: &str| {
        let mut rows = rows(&engine, sql).1;
        rows.sort();
        rows
    };
    let all = "SELECT id, s, CASE WHEN id % 5 > 0 THEN id % 5 - 3 END AS n, DATE '2024-02-28' + (id % 3)::INT AS day FROM t";
    let folder = directory.0.display();
    for format in FORMATS {
        for (number, by) in ["s", "n, day", "day, s, n"].into_iter().enumerate() {
            let path = format!("{folder}/{format}-{number}");
            engine.query(&format!("COPY ({all}) TO '{path}' (FORMAT {format}, PARTITION_BY ({by}))")).unwrap();
            let read = format!("SELECT id, s, n, day FROM '{path}/**/*.{format}'");
            // In CSV, an empty text is read as null, but not in the name of a folder.
            let expected = if format == "csv" && by == "n, day" { all.replace("id, s,", "id, nullif(s, '') AS s,") } else { all.into() };
            assert_eq!(sorted(&read), sorted(&expected), "{format} by {by}");
            assert_eq!(sorted(&format!("{read} WHERE s = 'a=b' OR s IS NULL")), sorted(&format!("SELECT * FROM ({expected}) WHERE s = 'a=b' OR s IS NULL")), "{format} by {by}");
        }
    }
}

/// Only the ones that a filter needs are opened.
#[test]
fn other_files_stay_closed() {
    let directory = events("closed-folders");
    let engine = engine();
    for format in FORMATS {
        let months = format!("'{}/{format}/year-month/*/*/*.{format}'", directory.0.display());
        let cities = format!("'{}/{format}/city/**/*.{format}'", directory.0.display());
        for (sql, files) in [
            (format!("SELECT count(*) FROM {months} WHERE year = 2023"), "12 of 36"),
            (format!("SELECT sum(x) FROM {months} WHERE year >= 2023 AND month = 2 AND x > 5"), "2 of 36"),
            // Several of them in one condition.
            (format!("SELECT sum(x) FROM {months} WHERE year * 100 + month > 202410"), "2 of 36"),
            (format!("SELECT sum(x) FROM {months} WHERE make_date(year, month, 1) = DATE '2023-05-01' OR year = 2022 AND month = 1"), "2 of 36"),
            (format!("SELECT sum(x) FROM {months} WHERE year = 2024 AND filename LIKE '%month=1%'"), "4 of 36"),
            (format!("WITH t AS (SELECT * FROM {months}) SELECT max(id) FROM t WHERE month BETWEEN 3 AND 4"), "6 of 36"),
            (format!("CREATE VIEW v AS SELECT year AS y, x FROM {months}; SELECT sum(x) FROM v WHERE y < 2023"), "12 of 36"),
            (format!("SELECT year, n FROM (SELECT year, count(*) AS n FROM {months} GROUP BY year) WHERE year = 2024"), "12 of 36"),
            (format!("SELECT count(*) FROM {months} a JOIN {months} b ON a.id = b.id AND a.month = b.month WHERE a.year = 2023 AND b.year = 2024"), "24 of 36"),
            (format!("SELECT count(*) FROM {months} WHERE year = 1999"), "0 of 36"),
            (format!("SELECT count(*) FROM {cities} WHERE city IS NULL"), "1 of 8"),
            (format!("SELECT count(*) FROM {cities} WHERE city > 'a'"), "4 of 8"),
        ] {
            assert_eq!(opened(&engine, &sql).as_deref(), Some(files), "{sql}");
        }
        for sql in [format!("SELECT count(*) FROM {months}"), format!("SELECT count(*) FROM {months} WHERE x = 5"), format!("SELECT count(*) FROM {months} WHERE year = 2023 OR x = 5")] {
            assert_eq!(opened(&engine, &sql), None, "{sql}");
        }
    }
}

/// These need nothing but the footers.
#[test]
fn from_the_footers() {
    let directory = events("folders-and-footers");
    let engine = engine();
    let path = |by: &str| format!("'{}/parquet/{by}/*/*/*.parquet'", directory.0.display());
    let queries = [
        format!("SELECT count(*), min(year), max(month) FROM {}", path("year-month")),
        format!("SELECT count(*), min(id), max(id) FROM {} WHERE year = 2023 AND month > 6", path("year-month")),
        format!("SELECT count(n), min(n), max(day) FROM {}", path("day-n")),
        format!("SELECT count(n), min(n), count(*) FROM {} WHERE day < DATE '2024-02-28'", path("day-n")),
    ];
    for (sql, expected) in queries.iter().zip(expected("", &queries)) {
        let result = engine.query(sql).unwrap();
        let reads = result.record.iter().filter(|note| note.text.contains("reading ")).count();
        check(sql, engine.query(sql), &expected);
        assert_eq!(reads, 0, "{sql}: {:?}", result.record.iter().map(|note| &note.text).collect::<Vec<_>>());
    }
}

/// Folders that aren't what they seem.
#[test]
fn unusual_folders() {
    let directory = Directory::new("unusual-folders");
    let root = directory.0.display();
    let add = |folder: &str, columns: &str| {
        std::fs::create_dir_all(directory.0.join(folder)).unwrap();
        duckdb(&format!("COPY (SELECT {columns}) TO '{root}/{folder}/f.parquet'"));
    };
    let engine = engine();
    let all = |of: &str| {
        let (names, mut rows) = rows(&engine, &format!("SELECT * FROM '{root}/{of}/**/*.parquet'"));
        rows.sort();
        format!("{}: {}", names.join(" "), rows.join("; "))
    };
    for (folders, columns, expected) in [
        // Zeros at the start would be lost with numbers.
        (&["a/m=1", "a/m=02"][..], "1 AS id", "id m: 1 02; 1 1"),
        (&["b/k=1", "b/other"], "1 AS id", "id: 1; 1"),
        (&["c/k=1/j=5", "c/j=6/k=2"], "1 AS id", "id j k: 1 5 1; 1 6 2"),
        (&["d/K=1/k=2"], "1 AS id", "id K: 1 1"),
        (&["e/id=7", "e/id=8"], "1 AS id, 2 AS x", "id x: 7 2; 8 2"),
        (&["f/filename=x"], "1 AS id", "id filename: 1 x"),
        (&["g/k=__HIVE_DEFAULT_PARTITION__", "g/k=5"], "1 AS id", "id k: 1 5; 1 NULL"),
        (&["h/a%20b=%C5%BC%2Fy"], "1 AS id", "id a%20b: 1 ż/y"),
        (&["i/k=a=b"], "1 AS id", "id: 1"),
        // What the folder says is right, whatever type the column has in the file, and also if we can't read that one.
        (&["j/day=2024-05-01"], "'x' AS day, 1 AS id", "day id: 2024-05-01 1"),
        (&["k/s=5"], "1 AS id, {'a': 1} AS s", "id s: 1 5"),
    ] {
        folders.iter().for_each(|folder| add(folder, columns));
        assert_eq!(all(&folders[0][..1]), expected);
    }
}
