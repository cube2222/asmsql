//! Queries of the engine over Vortex files, which have to return the same as over Parquet files with the same rows.

use crate::common::{file, files, folder};
use runtime::{ByCode, Engine, GroupOptions, JoinOptions, Options, rows_by_code};
use std::{fs, path::PathBuf};
use vortex::VortexFormat;

/// With pieces that are neither a multiple of a batch nor of a zone.
const ROWS_OF_PIECE: usize = 960;

fn engine(threads: usize) -> Engine {
    // With a single thread, columns are also read later if that saves nothing.
    let late_from = if threads == 1 { 0 } else { Options::default().late_from };
    Engine::new(Options { threads, late_from, ..Options::default() }).with_format(parquet::ParquetFormat::default()).with_format(VortexFormat { rows_of_piece: ROWS_OF_PIECE })
}

/// The rows, or what's wrong. Names of files don't matter, because each format has others.
fn result_of(engine: &Engine, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    let result = engine.query(sql).map_err(|error| error.to_string().replace(".vortex", "").replace(".parquet", ""))?;
    Ok(result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect())
}

/// Runs a query over both, each with its table in place of `t`. Returns whether it has a result, because an error should be the same as well.
#[track_caller]
fn compare_two(engine: &Engine, (sql, table): (&str, &str), (other_sql, other_table): (&str, &str)) -> bool {
    let [found, expected] = [(sql, table), (other_sql, other_table)].map(|(sql, table)| result_of(engine, &sql.replace("FROM t", &format!("FROM {table}")).replace("JOIN t", &format!("JOIN {table}"))));
    if found != expected {
        let row = found.iter().flatten().zip(expected.iter().flatten()).position(|(found, expected)| found != expected);
        let short = |result: &Result<Vec<Vec<Option<String>>>, String>| match (result, row) {
            (Ok(rows), Some(row)) => format!("{:.300}", format!("{:?} in row {row}", rows[row])),
            (Ok(rows), None) => format!("{} rows", rows.len()),
            (Err(error), _) => error.clone(),
        };
        panic!("{sql}, over {table}:\n{}\ninstead of\n{}", short(&found), short(&expected));
    }
    found.is_ok()
}

#[track_caller]
fn compare(engine: &Engine, sql: &str, vortex: &str, parquet: &str) -> bool {
    compare_two(engine, (sql, vortex), (sql, parquet))
}

/// The path of one of our files, as a table.
fn path(name: &str) -> String {
    format!("'{}/{name}'", folder().display())
}

/// Every column of all files, alone and with others.
#[test]
fn all_columns() {
    let engine = engine(2);
    let mut worked = 0;
    for name in files() {
        let (vortex, parquet) = (path(&format!("{name}.vortex")), path(&format!("{}.parquet", name.split('.').next().unwrap())));
        // Parquet doesn't say what bytes are, so they are texts there. And it doesn't have some types at all.
        let columns: Vec<(String, String)> = result_of(&engine, &format!("DESCRIBE SELECT * FROM {vortex}")).unwrap().into_iter().map(|row| (row[0].clone().unwrap(), row[1].clone().unwrap())).collect();
        let columns: Vec<&(String, String)> = columns.iter().filter(|(name, _)| !["float16", "nothing"].contains(&&name[..])).collect();
        let of = |column: &str, ty: &str, format: &str| if ty == "BLOB" && format == "parquet" { format!("encode(\"{column}\")") } else { format!("\"{column}\"") };
        let compare_with = |sql: &dyn Fn(&str) -> String| compare_two(&engine, (&sql("vortex"), &vortex), (&sql("parquet"), &parquet)) as usize;
        for (column, ty) in &columns {
            let x = |format: &str| of(column, ty, format);
            // Conditions with a value from the middle, which is a constant or the result of a subquery, and as the key of a join.
            let value = result_of(&engine, &format!("SELECT {}::VARCHAR FROM {vortex} ORDER BY 1 LIMIT 1 OFFSET (SELECT count({0}) // 2 FROM {vortex})", x("vortex"))).ok().and_then(|rows| rows.first()?[0].clone()).unwrap_or_default().replace('\'', "''");
            let queries: [&dyn Fn(&str) -> String; 13] = [
                &|format| format!("SELECT {} FROM t", x(format)),
                &|format| format!("SELECT count(*), count({0}), count(DISTINCT {0}::VARCHAR), max({0}::VARCHAR) FROM t", x(format)),
                &|format| format!("SELECT min({0}), max({0}) FROM t", x(format)),
                &|format| format!("SELECT {} AS x, count(*) FROM t GROUP BY x ORDER BY x", x(format)),
                &|format| format!("SELECT {0} FROM t WHERE {0} IS NOT NULL LIMIT 5 OFFSET 3", x(format)),
                &|format| format!("SELECT {0} FROM t WHERE {0}::VARCHAR LIKE '%1%'", x(format)),
                &|format| format!("SELECT {0} FROM t ORDER BY {0} DESC LIMIT 20", x(format)),
                &|format| format!("SELECT count(*), min({0}), max({0}) FROM t WHERE {0} = '{value}'", x(format)),
                &|format| format!("SELECT {0}, count(*) FROM t WHERE {0} < '{value}' GROUP BY 1 ORDER BY 1", x(format)),
                &|format| format!("SELECT count(*) FROM t WHERE {0} >= '{value}' OR {0} IS NULL", x(format)),
                &|format| format!("SELECT count(*) FROM t WHERE {0} > (SELECT min({0}) FROM t)", x(format)),
                &|format| format!("SELECT count(*) FROM t JOIN (SELECT DISTINCT {0} AS k FROM t WHERE {0} <= '{value}') AS u ON {0} = u.k", x(format)),
                &|format| format!("SELECT {0} FROM t ORDER BY {0} LIMIT 7 OFFSET 2", x(format)),
            ];
            worked += queries.iter().map(|sql| compare_with(sql)).sum::<usize>();
        }
        let all = |format: &str| columns.iter().map(|(column, ty)| of(column, ty, format)).collect::<Vec<_>>().join(", ");
        worked += compare_with(&|format| format!("SELECT {} FROM t", all(format)));
        for (column, ty) in columns.iter().take(5) {
            worked += compare_with(&|format| format!("SELECT {} AS first, {} FROM t ORDER BY ALL LIMIT 3", of(column, ty, format), all(format)));
        }
    }
    assert!(worked > 2000, "only {worked} queries have no error");
}

/// Distances between lists of floats only need their numbers, which are never put together as lists.
#[test]
fn vectors() {
    let engine = engine(2);
    let mut worked = 0;
    for name in ["nested.vortex", "small_nested.0_54.vortex", "no_rows.vortex"] {
        let (vortex, parquet) = (path(name), path(&format!("{}.parquet", name.split('.').next().unwrap())));
        for v in ["three", "floats"] {
            let queries = [
                format!("SELECT list_dot_product({v}, {v}) FROM t"),
                format!("SELECT list_distance({v}, [1, 2.5, 3]) FROM t WHERE len({v}) = 3"),
                format!("SELECT list_cosine_distance({v}, [0.1, 2.5, 3]) FROM t WHERE len({v}) = 3"),
                // For all rows, and then again for some of them.
                format!("SELECT list_dot_product({v}, {v}) AS d, {v}[1] IS NULL FROM t WHERE list_dot_product({v}, {v}) > 500 ORDER BY d DESC"),
                format!("SELECT list_dot_product({v}, {v}) AS d FROM t WHERE {v}[1] < 20 ORDER BY d LIMIT 10"),
                // Something else needs the lists.
                format!("SELECT {v}, list_dot_product({v}, {v}) FROM t"),
                format!("SELECT count(*) FROM t WHERE list_dot_product({v}, {v}) IS NULL"),
                // Not all of them have the same length.
                format!("SELECT list_distance({v}, [1, 2.5, 3]) FROM t"),
                format!("SELECT {v}::FLOAT[3] <-> [1, 2.5, 3], {v} <#> '[1, 2, 3]', TRY_CAST({v} AS DOUBLE[2]) FROM t WHERE len({v}) = 3"),
                format!("SELECT max(list_distance({v}, (SELECT {v} FROM t WHERE len({v}) = 3 LIMIT 1))) FROM t WHERE len({v}) = 3"),
            ];
            worked += queries.iter().filter(|sql| compare(&engine, sql, &vortex, &parquet)).count();
        }
    }
    assert!(worked > 50, "only {worked} queries have no error");
    // The file says that one of them has a fixed length.
    for name in ["nested.vortex", "nested.parquet"] {
        let types = result_of(&engine, &format!("SELECT typeof(three), typeof(floats), typeof({{'v': three}}) FROM {} LIMIT 1", path(name))).unwrap();
        assert_eq!(types[0].iter().flatten().collect::<Vec<_>>(), ["FLOAT[3]", "DOUBLE[]", "STRUCT(v FLOAT[3])"], "{name}");
    }
}

/// Texts come as codes, and each piece of a column can have another dictionary. Groups need their entries until the end of a part, also if the next piece is open already.
#[test]
fn groups_by_codes() {
    let mut found = 0;
    for (by_code, threads) in [(ByCode::Always, 1), (ByCode::Always, 3), (ByCode::Adaptive, 1)] {
        for rows_of_piece in [ROWS_OF_PIECE, 1 << 20] {
            let options = Options { threads, groups: GroupOptions { by_code, ..GroupOptions::default() }, ..Options::default() };
            let engine = Engine::new(options).with_format(parquet::ParquetFormat::default()).with_format(VortexFormat { rows_of_piece });
            for name in files() {
                let (vortex, parquet) = (path(&format!("{name}.vortex")), path(&format!("{}.parquet", name.split('.').next().unwrap())));
                let columns = result_of(&engine, &format!("DESCRIBE SELECT * FROM {vortex}")).unwrap();
                let texts: Vec<String> = columns.iter().filter(|row| row[1].as_deref() == Some("VARCHAR")).map(|row| format!("\"{}\"", row[0].as_ref().unwrap())).collect();
                for (number, text) in texts.iter().enumerate() {
                    // Parquet does that as well.
                    let before = rows_by_code();
                    engine.query(&format!("SELECT {text}, count(*) FROM {vortex} GROUP BY 1")).unwrap();
                    found += rows_by_code() - before;
                    let other = &texts[(number + 1) % texts.len()];
                    for sql in [
                        format!("SELECT {text} AS x, count(*) FROM t GROUP BY x ORDER BY x"),
                        format!("SELECT {text} AS x, {other} AS y, count(*), sum(length({other})) FROM t GROUP BY x, y ORDER BY x, y"),
                        format!("SELECT upper({text}) AS x, count(*) FROM t WHERE {other} > 'a' GROUP BY x ORDER BY x"),
                        format!("SELECT count(DISTINCT {text}) FROM t"),
                    ] {
                        assert!(compare(&engine, &sql, &vortex, &parquet), "{sql} has to work");
                    }
                }
            }
        }
    }
    assert!(found > 100_000, "only {found} rows were grouped by code");
}

/// The same for numbers, which are also looked up by code as the key of a join. Nulls have an entry in these dictionaries.
#[test]
fn joins_and_groups_by_codes_of_numbers() {
    let (vortex, parquet) = (path("many_texts.vortex"), path("many_texts.parquet"));
    for (by_code, threads, rows_of_piece) in [(ByCode::Always, 1, ROWS_OF_PIECE), (ByCode::Always, 3, ROWS_OF_PIECE), (ByCode::Always, 1, 1 << 20), (ByCode::Adaptive, 1, 1 << 20), (ByCode::Never, 1, 1 << 20)] {
        let options = Options { threads, groups: GroupOptions { by_code, ..GroupOptions::default() }, joins: JoinOptions { by_code, ..JoinOptions::default() }, ..Options::default() };
        let engine = Engine::new(options).with_format(parquet::ParquetFormat::default()).with_format(VortexFormat { rows_of_piece });
        for (key, other) in [("store", "account"), ("account", "store")] {
            let some = format!("(SELECT DISTINCT {key} AS k, {key} % 5 AS v FROM t WHERE {key} % 3 = 1)").replace("FROM t", &format!("FROM {parquet}"));
            for sql in [
                format!("SELECT {key}, count(*), sum({other}), min(page) FROM t GROUP BY 1 ORDER BY 1"),
                format!("SELECT {key}, {other}, count(*) FROM t GROUP BY 1, 2 ORDER BY 1, 2"),
                format!("SELECT {key}, count(*) FROM t WHERE {other} > 50 AND page LIKE '%fox%' GROUP BY 1 ORDER BY 1"),
                format!("SELECT count(*), sum(v), sum({other}), count({key}) FROM t JOIN {some} AS s ON {key} = k"),
                format!("SELECT v, count(*), sum({other}) FROM t LEFT JOIN {some} AS s ON {key} = k GROUP BY 1 ORDER BY 1"),
                format!("SELECT count(*), sum({other}) FROM t WHERE {key} NOT IN (SELECT k FROM {some} AS s WHERE k IS NOT NULL)"),
                format!("SELECT count(*), sum({key}), max(page) FROM t WHERE EXISTS (SELECT 1 FROM {some} AS s WHERE k = {key}) AND {other} % 2 = 0"),
                format!("SELECT {key}, page FROM t JOIN {some} AS s ON {key} = k WHERE {other} % 7 = 3 ORDER BY ALL"),
            ] {
                assert!(compare(&engine, &sql, &vortex, &parquet), "{sql} has to work");
            }
        }
    }
}

/// Conditions with `LIKE '%x%'`, which are searched for in the codes of texts, about every column with texts. `x` is a part of one of them.
#[test]
fn patterns() {
    let engine = engine(2);
    let mut state = 1;
    let mut below = |n: usize| random::next(&mut state) as usize % n;
    let mut compared = 0;
    for name in ["many_rows", "many_texts", "texts", "small_texts.0_36", "small_texts.0_54", "duckdb"] {
        let (vortex, parquet) = (path(&format!("{name}.vortex")), path(&format!("{}.parquet", name.split('.').next().unwrap())));
        let described = result_of(&engine, &format!("DESCRIBE SELECT * FROM {vortex}")).unwrap();
        for column in described.iter().filter(|row| row[1].as_deref() == Some("VARCHAR")).map(|row| format!("\"{}\"", row[0].as_ref().unwrap())) {
            let texts: Vec<String> = result_of(&engine, &format!("SELECT {column} FROM {parquet} WHERE {column} <> ''")).unwrap().into_iter().map(|mut row| row[0].take().unwrap()).collect();
            for _ in 0..12 {
                let mut like = || {
                    let text: Vec<char> = if texts.is_empty() { vec!['a'] } else { texts[below(texts.len())].chars().collect() };
                    let start = below(text.len());
                    let part: String = text[start..text.len().min(start + 1 + below(8))].iter().filter(|char| !"%_\\'".contains(**char)).collect();
                    format!("{column} {}LIKE '%{part}%'", ["", "NOT "][below(2)])
                };
                let (first, second) = (like(), like());
                let condition = match below(5) {
                    0 | 1 => first.clone(),
                    2 => format!("{first} OR {second}"),
                    3 => format!("{first} AND {second}"),
                    _ => format!("CASE WHEN {first} THEN length({column}) % 2 = 0 ELSE {second} END"),
                };
                // With a number for each row, so that some of them can be picked first.
                let rows = format!("(SELECT {column}, row_number() OVER () AS n FROM t) AS r");
                let latest = format!("(SELECT * FROM {rows} QUALIFY row_number() OVER (PARTITION BY n % 90 ORDER BY n DESC) = 1) AS w");
                for sql in [
                    format!("SELECT {column} FROM t WHERE {condition}"),
                    format!("SELECT count(*), max({column}), count(*) FILTER (WHERE {second}) FROM t WHERE {condition}"),
                    format!("SELECT {first}, upper({column}) FROM t"),
                    format!("SELECT n, {column} FROM {rows} WHERE n % 40 = 3 AND ({condition})"),
                    format!("SELECT n, {column} FROM {latest} WHERE {condition} ORDER BY n"),
                    // Only the best rows of the file are read.
                    format!("SELECT {column} FROM (SELECT * FROM t QUALIFY row_number() OVER (PARTITION BY length({column}) % 7 ORDER BY {column}) = 1) AS w WHERE {condition} ORDER BY ALL"),
                ] {
                    assert!(compare(&engine, &sql, &vortex, &parquet), "{sql}");
                    compared += 1;
                }
            }
        }
    }
    println!("compared {compared} queries");
    assert!(compared > 1000);
}

/// What the engine adds to every format, over several files.
#[test]
fn several_files() {
    let to = std::env::temp_dir().join(format!("vortex-queries-{}", std::process::id()));
    for (number, name) in ["many_rows", "many_rows", "many_rows"].into_iter().enumerate() {
        let folder = to.join(format!("part={}", number / 2));
        fs::create_dir_all(&folder).unwrap();
        for ending in ["vortex", "parquet"] {
            fs::copy(PathBuf::from(crate::common::folder()).join(format!("{name}.{ending}")), folder.join(format!("{number}.{ending}"))).unwrap();
        }
    }
    let [vortex, parquet] = ["vortex", "parquet"].map(|ending| format!("'{}/*/*.{ending}'", to.display()));
    for threads in [1, 4] {
        let engine = engine(threads);
        for sql in [
            "SELECT count(*) FROM t",
            "SELECT part, count(*) FROM t GROUP BY part ORDER BY part",
            "SELECT count(*) FROM t WHERE part = 1",
            "SELECT split_part(split_part(filename, '/', -1), '.', 1) AS file, count(*) FROM t WHERE part < 1 GROUP BY file ORDER BY file",
            "SELECT count(*) FROM (SELECT * FROM t LIMIT 5000)",
            "SELECT count(*) FROM (SELECT DISTINCT random() FROM t)",
            "SELECT DISTINCT * FROM t ORDER BY ALL LIMIT 1000",
            "SELECT x.id, y.price FROM t AS x LEFT JOIN t AS y ON x.id = y.id + 1 AND x.filename = y.filename WHERE x.id < 50 ORDER BY ALL",
            "SELECT text, count(*), sum(price) FROM t WHERE zone % 3 = 1 GROUP BY text ORDER BY text LIMIT 100",
            "SELECT filename LIKE '%/0.%' AS first, id FROM t WHERE id % 1000 = 7 ORDER BY id DESC, first LIMIT 30",
            // The best rows are found by a few columns, and then the others are read of only these. The same `id` can come several times.
            "SELECT * FROM (SELECT * FROM t WHERE filename LIKE '%/1.%') ORDER BY id DESC, price, text LIMIT 5",
            "SELECT zone, part, text, price, id FROM t WHERE filename LIKE '%/1.%' AND zone = 1 ORDER BY id, price, text LIMIT 5 OFFSET 700",
            "SELECT count(*), min(id), max(id), sum(price) FROM t WHERE zone = 1",
            // Only the best rows are read, and a function of a text leaves out some of them.
            "SELECT id, price, text, upper(text) FROM (SELECT * FROM t QUALIFY row_number() OVER (PARTITION BY zone, id % 500 ORDER BY id DESC, price, text) = 1) WHERE length(text) % 2 = 1 ORDER BY ALL",
            // Zones say that the first rows of a piece aren't needed, and the others still have to be found again.
            "SELECT * FROM (SELECT * FROM t WHERE id BETWEEN 9000 AND 9100) ORDER BY id DESC, price, text LIMIT 7",
            "SELECT id, price, text FROM (SELECT * FROM t WHERE id BETWEEN 9000 AND 9100 QUALIFY row_number() OVER (PARTITION BY zone, id % 50 ORDER BY id DESC, price, text) = 1) ORDER BY ALL",
            "SELECT count(*), min(text), max(price) FROM t WHERE id BETWEEN 9000 AND 9100",
            "SELECT x.id, x.text FROM t AS x JOIN (SELECT 16000 + i AS id FROM generate_series(1, 5) AS s(i)) AS y ON x.id = y.id ORDER BY ALL",
        ] {
            assert!(compare(&engine, sql, &vortex, &parquet), "{sql} has to work");
        }
    }
    fs::remove_dir_all(to).unwrap();
}

/// Files whose columns are in another order, or that don't have all of them.
#[test]
fn other_columns() {
    let engine = engine(2);
    // These are by different versions of the writer.
    let (old, new) = (path("small_numbers.0_36.vortex"), path("small_numbers.0_54.vortex"));
    let parquet = path("small_numbers.parquet");
    let columns: Vec<String> = result_of(&engine, &format!("DESCRIBE SELECT * FROM {parquet}")).unwrap().into_iter().map(|row| format!("\"{}\"", row[0].clone().unwrap())).collect();
    for (first, second) in [(&old, &new), (&new, &old)] {
        for column in &columns {
            compare(&engine, &format!("SELECT {column} AS x, count(*) FROM t GROUP BY x ORDER BY x"), &format!("read_vortex([{first}, {second}])"), &format!("read_parquet([{parquet}, {parquet}])"));
        }
    }
    let [vortex, parquet] = [("vortex", "read_vortex"), ("parquet", "read_parquet")].map(|(ending, function)| (path(&format!("texts.{ending}")), path(&format!("numbers.{ending}")), function));
    let [by_name_vortex, by_name_parquet] = [&vortex, &parquet].map(|(texts, numbers, function)| format!("{function}([{texts}, {numbers}], union_by_name = true)"));
    assert!(compare(&engine, "SELECT count(*) FROM t", &by_name_vortex, &by_name_parquet));
    let of = |table: &str| result_of(&engine, &format!("DESCRIBE SELECT * FROM {table}")).unwrap().into_iter().map(|row| row[0].clone().unwrap()).collect::<Vec<_>>();
    let columns = [of(&vortex.0), of(&vortex.1)];
    let is_in_both = |column: &String| columns.iter().all(|columns| columns.contains(column));
    let only_in_first = columns[0].iter().find(|column| !is_in_both(column)).unwrap();
    assert!(columns[0].iter().any(|column| is_in_both(column)), "some have two types");
    // Bytes are a text in Parquet.
    let columns: Vec<&String> = columns.iter().flatten().filter(|column| *column != "bytes").collect();
    assert!(columns.len() > 10);
    for column in columns {
        assert!(compare(&engine, &format!("SELECT count(*), count(\"{column}\"), min(\"{column}\"::VARCHAR) FROM t"), &by_name_vortex, &by_name_parquet), "{column} has to work");
    }
    // Without the option, the first file says what the columns are, and then it's an error if one is missing, or if a value can't be converted. But only if a query needs the column.
    let of_both = |(texts, numbers, function): &(String, String, &str)| format!("{function}([{texts}, {numbers}])");
    let missing = format!("SELECT \"{only_in_first}\" FROM t");
    assert!(!compare(&engine, &missing, &of_both(&vortex), &of_both(&parquet)));
    let error = result_of(&engine, &missing.replace("FROM t", &format!("FROM {}", of_both(&vortex)))).unwrap_err();
    assert!(error.contains("which isn't the same in all files: it's VARCHAR in"), "{error}");
    for sql in ["SELECT count(*) FROM t", "SELECT few, count(*) FROM t GROUP BY few ORDER BY few"] {
        assert!(compare(&engine, sql, &of_both(&vortex), &of_both(&parquet)), "{sql} has to work");
    }
    let turned = |(texts, numbers, function): &(String, String, &str)| format!("{function}([{numbers}, {texts}])");
    assert!(!compare(&engine, "SELECT sum(few) FROM t", &turned(&vortex), &turned(&parquet)), "not every text is a number");
}

/// The name of the function says what it is then.
#[test]
fn a_file_without_its_ending() {
    let to = std::env::temp_dir().join(format!("vortex-without-ending-{}", std::process::id()));
    fs::write(&to, file("numbers")).unwrap();
    let engine = engine(1);
    assert_eq!(result_of(&engine, &format!("SELECT count(*) FROM read_vortex('{}')", to.display())), result_of(&engine, &format!("SELECT count(*) FROM {}", path("numbers.vortex"))));
    fs::remove_file(to).unwrap();
}
