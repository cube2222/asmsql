//! Arrays with a fixed length, such as `FLOAT[768]`, and how far these are from each other. Where DuckDB does the same, it's compared with that.

use crate::common::*;
use runtime::{Engine, MemoryColumn, MemoryTable, Options};
use std::{collections::BTreeSet, fs, path::Path, process::Command};

/// `SELECT` with these expressions, as a single text.
fn run(engine: &Engine, sql: &str) -> Result<String, String> {
    let result = engine.query(&format!("SELECT {sql}")).map_err(|error| error.to_string())?;
    let value = |value: Option<runtime::Value>| value.map_or("NULL".to_string(), |value| value.to_string());
    Ok(result.rows.iter().map(|row| row.map(value).collect::<Vec<_>>().join(" | ")).collect::<Vec<_>>().join("\n"))
}

#[test]
fn types_and_casts() {
    let engine = make_engine(Options::default());
    for (sql, expected) in [
        ("[1, 2.5, 3]::FLOAT[3], typeof([1, 2]::FLOAT[2]), typeof([1, 2]::DOUBLE[2]), typeof([1, 2]::REAL ARRAY[2])", "[1.0, 2.5, 3.0] | FLOAT[2] | DOUBLE[2] | FLOAT[2]"),
        ("typeof([1, 2]::vector(2)), typeof([1, 2]::vector), typeof([1, 2]::VECTOR(2))", "FLOAT[2] | FLOAT[] | FLOAT[2]"),
        ("'[1, 2.5, -1.2e-05]'::FLOAT[3], ' [ 1,2 ] '::vector(2), TRY_CAST('[1, 2' AS FLOAT[2]), TRY_CAST('[1, \"a\"]' AS FLOAT[2])", "[1.0, 2.5, -1.2e-05] | [1.0, 2.0] | NULL | NULL"),
        ("'[1, 2.5]'::vector, '[1, -2e5]'::DOUBLE[], TRY_CAST('[1, x]' AS FLOAT[]), typeof('[1, 2.5]'::vector), [1, 2]::FLOAT[2] <-> '[1, 2]'::vector", "[1.0, 2.5] | [1.0, -200000.0] | NULL | FLOAT[] | 0.0"),
        ("TRY_CAST([1, 2] AS FLOAT[3]), TRY_CAST([1, NULL] AS FLOAT[2]), TRY_CAST([1, 2] AS FLOAT[2]), NULL::FLOAT[3], typeof(NULL::FLOAT[3])", "NULL | NULL | [1.0, 2.0] | NULL | FLOAT[3]"),
        ("[1, 2]::FLOAT[2]::DOUBLE[2], typeof([1, 2]::FLOAT[2]::FLOAT[]), [1, 2]::FLOAT[2]::VARCHAR, [1, 2]::FLOAT[2]::INTEGER[]", "[1.0, 2.0] | FLOAT[] | [1.0, 2.0] | [1, 2]"),
        // All functions of lists take them as well. What these return can have any length.
        ("a[1], a[-1], len(a), list_sum(a), a || a, typeof(a || a), typeof(list_reverse(a)), array_to_string(a, '-'), list_transform(a, x -> x + 1) FROM (SELECT [1, 2, 3]::FLOAT[3] AS a)", "1.0 | 3.0 | 3 | 6.0 | [1.0, 2.0, 3.0, 1.0, 2.0, 3.0] | FLOAT[] | FLOAT[] | 1.0-2.0-3.0 | [2.0, 3.0, 4.0]"),
        ("a = [1, 2, 3], a < [1, 2, 4]::FLOAT[3], a IN ([1, 2, 3]), a IS NULL, a = [1, 2]::FLOAT[2] FROM (SELECT [1, 2, 3]::FLOAT[3] AS a)", "true | true | true | false | false"),
        ("max(a), count(DISTINCT a), list(a ORDER BY a), typeof(max(a)), typeof(list(a)) FROM (VALUES ([1, 2]::FLOAT[2]), ([3, 4]::FLOAT[2])) AS t(a)", "[3.0, 4.0] | 2 | [[1.0, 2.0], [3.0, 4.0]] | FLOAT[2] | FLOAT[2][]"),
        ("unnest([1, 2]::FLOAT[2])", "1.0\n2.0"),
        ("unnest([[1, 2]::FLOAT[2]], recursive := true)", "1.0\n2.0"),
        ("2 = ANY(a), [3, 4]::FLOAT[2] = ANY(l), list_contains(l, [1, 2]), a && [2], a @> [2, 1], l || a, typeof(l || l), typeof(l[1]), typeof(list_sort(l)), flatten(l), a[2:], list_zip(a, [1, 2]) FROM (SELECT [1, 2]::FLOAT[2] AS a, [[3, 4]::FLOAT[2]] AS l)",
            "true | true | false | true | true | [[3.0, 4.0], [1.0, 2.0]] | FLOAT[2][] | FLOAT[2] | FLOAT[2][] | [3.0, 4.0] | [2.0] | [(1.0, 1), (2.0, 2)]"),
        ("map(['a', 'b'], [1, 2]::FLOAT[2]), typeof(map(['a'], [[1, 2]::FLOAT[2]])), [1, 2]::FLOAT[2] BETWEEN [1, 1] AND [1, 3], greatest([1, 2]::FLOAT[2], [3, 4]::FLOAT[2]), hash([1, 2]::FLOAT[2]) = hash([1, 2]::FLOAT[])",
            "{a=1.0, b=2.0} | MAP(VARCHAR, FLOAT[2]) | true | [3.0, 4.0] | true"),
        ("{'v': [1, 2]::FLOAT[2]}, typeof({'v': [1, 2]::FLOAT[2]}), ({'v': [1, 2]::FLOAT[2]}).v[2], [[1, 2]::FLOAT[2]], [[1], [2]]::FLOAT[1][]", "{'v': [1.0, 2.0]} | STRUCT(v FLOAT[2]) | 2.0 | [[1.0, 2.0]] | [[1.0], [2.0]]"),
        ("typeof(a) FROM (SELECT [1, 2]::FLOAT[2] AS a UNION ALL SELECT [3, 4]::FLOAT[2]) LIMIT 1", "FLOAT[2]"),
        // In DuckDB, this is an error.
        ("a, typeof(a) FROM (SELECT [1, 2]::FLOAT[2] AS a UNION ALL SELECT [3]) ORDER BY a", "[1.0, 2.0] | FLOAT[]\n[3.0] | FLOAT[]"),
        ("coalesce(NULL, [1]::FLOAT[1]), typeof(coalesce([1]::FLOAT[1], [1]::DOUBLE[1])), CASE WHEN true THEN [1]::FLOAT[1] END, to_json([1, 2]::FLOAT[2])", "[1.0] | DOUBLE[1] | [1.0] | [1.0,2.0]"),
    ] {
        assert_eq!(run(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected, "{sql}");
    }
    let wrong = "needs exactly 3 numbers, and no nulls";
    for (sql, expected) in [
        ("[1, 2]::FLOAT[3]", wrong), ("'[1, 2]'::vector(3)", wrong), ("[1, 2, NULL]::FLOAT[3]", wrong), ("[1, 2]::FLOAT[2]::FLOAT[3]", "a cast from FLOAT[2] to FLOAT[3], because they have different lengths"), ("[x, 1]::FLOAT[3] FROM (VALUES (1), (2)) AS t(x)", wrong),
        ("[1, 2, x]::FLOAT[3] FROM (VALUES (1), (NULL)) AS t(x)", wrong),
        ("[1, 2, 3]::INTEGER[3]", "only FLOAT and DOUBLE can have a fixed length"), ("['a']::VARCHAR[1]", "There's VARCHAR[] for any length"),
        ("[1]::FLOAT[0]", "between 1 and 100000 numbers"), ("[1]::FLOAT[100001]", "between 1 and 100000 numbers"), ("[1]::vector(a)", "vector(a)"), ("'1, 2'::FLOAT[2]", ""), ("5::FLOAT[1]", ""),
    ] {
        let error = run(&engine, sql).expect_err(sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

#[test]
fn distances() {
    let engine = make_engine(Options::default());
    for (sql, expected) in [
        ("[1, 2]::FLOAT[2] <-> [4, 6], [1, 0]::FLOAT[2] <=> [0, 1], [1, 2]::FLOAT[2] <#> [3, 4], [1, 2]::FLOAT[2] <+> [4, -6]", "5.0 | 1.0 | -11.0 | 11.0"),
        ("[1, 2] <-> [4, 6], [1, 2]::vector <-> '[4, 6]', '[1, 2]' <-> [4, 6]::vector(2), typeof([1, 2]::vector <-> '[4, 6]'), typeof([1, 2] <+> [4, 6])", "5.0 | 5.0 | 5.0 | FLOAT | DOUBLE"),
        ("array_distance(a, b), array_cosine_distance(a, a), array_cosine_similarity(a, a), array_inner_product(a, b), array_negative_inner_product(a, b), array_dot_product(a, b), l1_distance(a, b), l2_distance(a, b), list_distance(a, b) FROM (SELECT [1, 2]::FLOAT[2] AS a, [4, 6]::DOUBLE[2] AS b)",
            "5.0 | 0.0 | 1.0 | 16.0 | -16.0 | 16.0 | 7.0 | 5.0 | 5.0"),
        // They come after `+`, and before all comparisons, as in PostgreSQL.
        ("[1, 2] <-> [4, 6] < 5.5, [1, 2] <-> [4, 6] = 5, 1 < [1, 2] <-> [4, 6], [1, 2] <=> [1, 2] IS NULL, 5 - ([1, 2] <-> [4, 6])", "true | true | true | false | 0.0"),
        ("1 <-5, 1<+5, 2 <> 1", "false | true | true"),
        ("NULL::FLOAT[2] <-> [1, 2], [1, 2]::FLOAT[2] <=> NULL, [0, 0]::FLOAT[2] <=> [1, 2]", "NULL | NULL | nan"),
    ] {
        assert_eq!(run(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected, "{sql}");
    }
    for (sql, expected) in [
        ("[1, 2]::FLOAT[2] <-> [1, 2, 3]::FLOAT[3]", "of FLOAT[2] and FLOAT[3], because both vectors need the same length"), ("[1, 2]::FLOAT[2] <-> [1, 2, 3]", "both vectors need the same length"), ("[1, 2]::FLOAT[2] <=> [1, NULL]", "a vector can't have nulls in it"), ("[1, 2] <-> 'abc'", ""), ("'[1]' <-> '[2]'", ""),
        ("1 <-> 2", "instead of a list"), ("['a'] <=> ['b']", "VARCHAR[]"),
    ] {
        let error = run(&engine, sql).expect_err(sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

/// The nearest rows of a table, with everything that people write for that, return the same as with the function of lists.
#[test]
fn nearest_rows() {
    let mut random = Random(1);
    let rows = 5000;
    let numbers: Vec<[f32; 3]> = (0..rows).map(|_| [(); 3].map(|_| random.below(2000) as f32 / 8.0 - 100.0)).collect();
    let mut engine = make_engine(Options::default());
    let column = |place: usize| MemoryColumn::typed(runtime::Type::Float32, &numbers.iter().map(|row| row[place].to_bits() as i32 as i64).collect::<Vec<_>>());
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&(0..rows as i64).collect::<Vec<_>>())), ("x".into(), column(0)), ("y".into(), column(1)), ("z".into(), column(2))]));
    let vectors = "WITH v AS (SELECT id, [x, y, z]::FLOAT[3] AS v, [x, y, z] AS list FROM t)";
    let query = |order: &str, filter: &str| cells(&engine.query(&format!("{vectors} SELECT id FROM v {filter} ORDER BY {order}, id LIMIT 20")).unwrap_or_else(|error| panic!("{order}: {error}")));
    let one = "[1.5, -20, 3e-01]";
    for filter in ["", "WHERE id % 7 = 3"] {
        for (function, ways) in [
            ("list_distance", vec![format!("v <-> {one}"), format!("v <-> '{one}'"), format!("v <-> {one}::vector(3)"), format!("array_distance(v, {one}::FLOAT[3])"), format!("v::DOUBLE[3] <-> {one}::FLOAT[3]")]),
            ("list_cosine_distance", vec![format!("v <=> {one}"), format!("array_cosine_distance({one}::FLOAT[3], v)")]),
            ("list_negative_inner_product", vec![format!("v <#> {one}"), format!("-array_inner_product(v, {one}::FLOAT[3])")]),
        ] {
            let expected = query(&format!("{function}(list, {one}::FLOAT[])"), filter);
            assert_eq!(expected.len(), 20);
            for way in ways {
                assert_eq!(query(&way, filter), expected, "{way} {filter}");
            }
        }
        assert_eq!(query("v <+> [1.5, -20, 0.25]", filter), query("abs(v[1] - 1.5) + abs(v[2] + 20) + abs(v[3] - 0.25)", filter), "{filter}");
    }
}

/// Whatever holds them keeps their type, and so do Parquet files, where the schema for Arrow says it. DuckDB, PyArrow and Polars have to read ours, and we read theirs.
#[test]
fn types_in_tables_and_files() {
    let (engine, directory) = (engine(), Directory::new("arrays"));
    let root = directory.0.display().to_string();
    let describe = |from: &str| {
        let result = engine.query(&format!("DESCRIBE {from}")).unwrap_or_else(|error| panic!("{from}: {error}"));
        result.rows.iter().map(|row| row.take(2).map(|part| part.unwrap().to_string()).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join(", ")
    };
    let select = "SELECT id, CASE WHEN id % 5 != 3 THEN [id, 0.5, -id]::FLOAT[3] END AS v, [id, 1]::DOUBLE[2] AS d, {'a': id::SMALLINT, 'v': [id]::FLOAT[1]} AS s, [[id, 1]::FLOAT[2], [2, 3]::FLOAT[2]] AS l, \
        map {'k': [id, 7]::vector(2)} AS m, [id, 1] AS i, 'x' || id AS t, id / 4::DECIMAL(9, 2) AS f, DATE '2020-01-01' + id::INTEGER AS day, TIMESTAMPTZ '2020-01-01 00:00:00+00' AS z, id::DECIMAL(25, 3) AS n, id > 2 AS b \
        FROM range(1, 4000) AS r(id)";
    let types = "id BIGINT, v FLOAT[3], d DOUBLE[2], s STRUCT(a SMALLINT, v FLOAT[1]), l FLOAT[2][], m MAP(VARCHAR, FLOAT[2]), i BIGINT[], t VARCHAR, f DOUBLE, day DATE, z TIMESTAMP WITH TIME ZONE, n DECIMAL(25,3), b BOOLEAN";
    assert_eq!(describe(select), types);
    let in_one_call = |sql: &str| cells(&engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")));
    for kind in ["VIEW", "TEMP TABLE"] {
        let result = in_one_call(&format!("CREATE {kind} a AS {select}; SELECT typeof(v), typeof(s), typeof(l), typeof(m), v <-> [1, 2, 3] FROM a LIMIT 1"));
        assert_eq!(result, in_one_call("SELECT 'FLOAT[3]', 'STRUCT(a SMALLINT, v FLOAT[1])', 'FLOAT[2][]', 'MAP(VARCHAR, FLOAT[2])', sqrt(2.25 + 16)::FLOAT"), "{kind}");
    }

    engine.query(&format!("COPY ({select}) TO '{root}/ours.parquet'")).unwrap();
    // Polars can't read intervals at all.
    engine.query(&format!("COPY (SELECT [1, 2]::FLOAT[2] AS pair, INTERVAL '1 month' AS i) TO '{root}/interval.parquet'")).unwrap();
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/queries/pyarrow_arrays.py");
    let output = Command::new("uv").args(["run", "--quiet", "--no-project", "--with", "pyarrow", "--with", "polars", "python"]).arg(python).arg(&directory.0).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let output = String::from_utf8(output.stdout).unwrap();
    for expected in ["pair: fixed_size_list<element: float>[2]", "v: fixed_size_list<element: float>[3]", "d: fixed_size_list<element: double>[2]", "l: list<element: fixed_size_list<element: float>[2]>", "i: list<element: int64>", "'v': [1.0, 0.5, -1.0]", "('v', Array(Float32, shape=(3,)))"] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    let query = "SELECT id, v, d, s, l, i, t, v[2], len(v), list_sum(d), list_dot_product(d, d) FROM '{}' ORDER BY id LIMIT 50";
    let of_duckdb = expected("", &[query.replace("{}", &format!("{root}/ours.parquet"))]).swap_remove(0);
    for (file, has_arrays) in [("ours", true), ("pyarrow", true), ("lists", false)] {
        let path = format!("{root}/{file}.parquet");
        assert_eq!(describe(&format!("SELECT * FROM '{path}'")), if has_arrays { types.to_string() } else { types.replace("[3]", "[]").replace("[2]", "[]").replace("[1]", "[]") }, "{file}");
        check(file, engine.query(&query.replace("{}", &path)), &of_duckdb);
    }
    assert_eq!(describe(&format!("SELECT * FROM '{root}/polars.parquet'")), "id BIGINT, v FLOAT[3], d DOUBLE[2]");
    let nearest = |file: &str, v: &str| in_one_call(&format!("SELECT id FROM '{root}/{file}.parquet' WHERE v IS NOT NULL ORDER BY {v} <-> [700, 1, -700], id LIMIT 10"));
    for (file, v) in [("ours", "v"), ("pyarrow", "v"), ("polars", "v"), ("ours", "v::FLOAT[]"), ("lists", "v::FLOAT[3]"), ("lists", "TRY_CAST(v AS vector(3))")] {
        assert_eq!(nearest(file, v), nearest("lists", "v"), "{v} in {file}");
    }
    // With several files, those of the first one count. With `union_by_name`, it's a list if not all of them say the same.
    let both = |first: &str, second: &str| format!("['{root}/{first}.parquet', '{root}/{second}.parquet']");
    assert!(describe(&format!("SELECT v FROM read_parquet({})", both("polars", "lists"))) == "v FLOAT[3]" && describe(&format!("SELECT v FROM read_parquet({})", both("lists", "polars"))) == "v FLOAT[]");
    assert_eq!(describe(&format!("SELECT v FROM read_parquet({}, union_by_name = true)", both("polars", "lists"))), "v FLOAT[]");
    let count = |files: &str| in_one_call(&format!("SELECT count(v), sum(v[1]), max(v <#> [1, 1, 1]) FROM read_parquet({files})"));
    assert_eq!(count(&both("polars", "lists")), count(&both("lists", "ours")));
    engine.query(&format!("COPY (SELECT 1::BIGINT AS id, [1, 2]::FLOAT[2] AS v) TO '{root}/two.parquet'")).unwrap();
    let error = engine.query(&format!("SELECT v FROM read_parquet({})", both("ours", "two"))).err().unwrap().to_string();
    assert!(error.contains("it's FLOAT[3] in") && error.contains("it's FLOAT[2] in"), "{error}");

    // What a file says about its arrays can be wrong.
    assert_eq!(describe(&format!("SELECT * FROM '{root}/wrong_length.parquet'")), "id BIGINT, v FLOAT[3]");
    assert_eq!(run(&engine, &format!("v, len(v) FROM '{root}/wrong_length.parquet' ORDER BY id")).unwrap(), "[1.0, 2.0, 3.0] | 3\n[1.0, 2.0] | 2\n[1.0, NULL, 3.0] | 3\nNULL | NULL");
    for (id, expected) in [(1, Ok("0.0")), (2, Err("both vectors need the same length")), (3, Err("both vectors need the same length, and no nulls")), (4, Ok("NULL"))] {
        let result = run(&engine, &format!("v <-> [1, 2, 3]::FLOAT[3] FROM '{root}/wrong_length.parquet' WHERE id = {id}"));
        assert!(match (&result, expected) { (Ok(ours), Ok(expected)) => ours == expected, (Err(ours), Err(expected)) => ours.contains(expected), _ => false }, "{id}: {result:?}");
    }
    for file in ["other_columns", "other_types", "no_schema"] {
        assert_eq!(describe(&format!("SELECT * FROM '{root}/{file}.parquet'")), "id BIGINT, v FLOAT[]", "{file}");
    }
    // Whatever it says, the results stay right.
    let bytes = fs::read(format!("{root}/ours.parquet")).unwrap();
    let name = b"ARROW:schema";
    let start = bytes.windows(name.len()).position(|part| part == name).unwrap() + name.len();
    let end = start + bytes[start..].windows(5).position(|part| part == b"asmsq").unwrap();
    let is_part = |byte: u8| byte.is_ascii_alphanumeric() || b"+/=".contains(&byte);
    let (mut random, mut types) = (Random(3), BTreeSet::new());
    for place in (start..end).filter(|place| is_part(bytes[*place])) {
        let mut changed = bytes.clone();
        changed[place] = b'A' + random.below(26) as u8;
        fs::write(format!("{root}/changed.parquet"), changed).unwrap();
        let result = run(&engine, &format!("typeof(v), v <-> [1, 0.5, -1] FROM '{root}/changed.parquet' WHERE id = 1"));
        let Some((ty, "0.0")) = result.as_ref().ok().and_then(|row| row.split_once(" | ")) else { panic!("{place}: {result:?}") };
        types.insert(ty.to_string());
    }
    assert!(types.contains("FLOAT[3]") && types.contains("FLOAT[]"), "{types:?}");
}

/// What DuckDB can do as well, it does in the same way.
#[test]
fn as_in_duckdb() {
    let engine = make_engine(Options::default());
    let rows = "(SELECT i, [i, i / 3.0, -i]::FLOAT[3] AS a, [i % 7, 2, 1]::FLOAT[3] AS b, [i, 1]::DOUBLE[2] AS d FROM range(300) AS r(i))";
    let queries: Vec<String> = [
        "SELECT i, round(array_distance(a, b)::DOUBLE, 3), round((a <-> b)::DOUBLE, 3), round(array_cosine_similarity(a, b)::DOUBLE, 3), round(array_cosine_distance(a, b)::DOUBLE, 3), round((a <=> b)::DOUBLE, 3) FROM t WHERE i > 0",
        "SELECT i, round(array_inner_product(a, b)::DOUBLE, 3), round(array_negative_inner_product(a, b)::DOUBLE, 3), array_dot_product(d, d), a <=> b FROM t WHERE i < 1",
        "SELECT i, a, b::FLOAT[], d::VARCHAR, a::DOUBLE[3], d::INTEGER[], a[2], a[1:2], len(a), a || b, a = b, a < b, a IS DISTINCT FROM b FROM t",
        "SELECT i FROM t ORDER BY array_distance(a, [20.5, 7, -19]::FLOAT[3]) LIMIT 15", "SELECT i FROM t ORDER BY a DESC LIMIT 15", "SELECT b, count(*), max(a), min(d) FROM t GROUP BY b",
        "SELECT x.i, y.i FROM t AS x JOIN t AS y ON x.a = y.b", "SELECT typeof(a), typeof(max(d)), typeof(list(a)), typeof({'x': a}), typeof(a || a), typeof(a[1]), typeof(a::DOUBLE[3]) FROM t GROUP BY a LIMIT 1",
        "SELECT i, TRY_CAST([i, i + 1] AS FLOAT[3]), TRY_CAST([i, i + 1] AS FLOAT[2]), ('[' || i || ', 2]')::FLOAT[2], TRY_CAST(CASE WHEN i % 2 = 0 THEN '[1, 2]' ELSE '[1]' END AS FLOAT[2]) FROM t",
        "SELECT i, CASE WHEN i % 2 = 0 THEN a ELSE b END, coalesce(CASE WHEN i % 3 = 0 THEN a END, b), typeof(CASE WHEN i % 2 = 0 THEN a ELSE b END) FROM t",
        "SELECT typeof(v), count(*) FROM (SELECT a AS v FROM t UNION ALL SELECT b FROM t) GROUP BY typeof(v)", "SELECT typeof(v), count(*) FROM (SELECT d AS v FROM t UNION ALL SELECT [1, 2]::FLOAT[2]) GROUP BY typeof(v)",
    ].iter().map(|sql| format!("WITH t AS {rows} {sql}")).collect();
    for (sql, expected) in queries.iter().zip(&expected("", &queries)) {
        let ours = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        check_any_order(sql, &ours, expected);
    }
}
