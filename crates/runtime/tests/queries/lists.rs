//! Lists: making them, looking into them, comparing, sorting, grouping and joining, compared with DuckDB.

use crate::common::*;
use compiler::lists::{Item, List, list_of, same_float, write_list};
use runtime::{Engine, MemoryColumn, MemoryTable, Options, Type, Value};
use std::fmt::Write;

/// A list, or a value of one, as it's stored.
#[derive(Clone)]
enum Stored {
    Number(i64),
    Bytes(Vec<u8>),
}

impl Stored {
    fn item(&self) -> Item<'_> {
        match self {
            Stored::Number(number) => Item::Number(*number),
            Stored::Bytes(bytes) => Item::Bytes(bytes),
        }
    }
}

/// Mostly one of a few, so that many lists are the same, or start in the same way.
fn value(ty: Type, random: &mut Random) -> Stored {
    if let Type::List(of) = ty {
        return Stored::Bytes(list(*of, 4, random));
    }
    match ty {
        Type::Text => {
            // The word itself would be the same as null in the results.
            let texts = ["a", "b", "ab", "", "Null", "it's", "a, b", "x y", " z", "[a]", "exactly 12 b", "a longer text with more than 12 bytes", "a longer text with more than 13 bytes", "ünï"];
            let count = if random.below(2) == 0 { 3 } else { texts.len() };
            Stored::Bytes(random.pick(&texts[..count]).as_bytes().to_vec())
        }
        Type::Float64 => Stored::Number(same_float(random.pick(&[0.0f64, 1.5, -2.25, 100.0, f64::INFINITY, f64::NAN, 0.1]).to_bits() as i64, ty)),
        _ if random.below(20) == 0 => Stored::Number(*random.pick(&[ty.stored().min(), ty.stored().max()])),
        _ => Stored::Number(random.below(5) as i64 - 1),
    }
}

fn list(of: Type, most: usize, random: &mut Random) -> Vec<u8> {
    let nulls = *random.pick(&[0, 0, 0, 2, 9]);
    let values: Vec<Option<Stored>> = (0..random.below(most)).map(|_| (random.below(10) >= nulls).then(|| value(of, random))).collect();
    list_of(of, &values.iter().map(|value| value.as_ref().map(Stored::item)).collect::<Vec<_>>())
}

/// Several columns with lists, and some values to look for in them.
struct Data {
    rows: usize,
    lists: Vec<(&'static str, Type, Vec<Option<Vec<u8>>>)>,
    numbers: Vec<Option<i64>>,
    places: Vec<Option<i64>>,
    texts: Vec<Option<String>>,
}

impl Data {
    fn new(rows: usize, random: &mut Random) -> Data {
        let int = Type::Int32;
        let columns = [("a", int, 4), ("a2", int, 3), ("b", Type::Int64, 5), ("d", Type::Float64, 4), ("s", Type::Text, 4), ("s2", Type::Text, 3), ("n", Type::list(int), 4), ("m", Type::list(Type::Text), 3), ("long", int, 300)];
        let lists = columns.map(|(name, of, most)| (name, of, (0..rows).map(|_| (random.below(9) > 0).then(|| list(of, most, random))).collect())).into();
        let mut some = |count: usize, less: i64| (0..rows).map(|_| (random.below(9) > 0).then(|| random.below(count) as i64 - less)).collect();
        let (numbers, places) = (some(6, 1), some(9, 4));
        let text = |random: &mut Random| if let Stored::Bytes(bytes) = value(Type::Text, random) { String::from_utf8(bytes).unwrap() } else { unreachable!() };
        Data { rows, lists, numbers, places, texts: (0..rows).map(|_| (random.below(9) > 0).then(|| text(random))).collect() }
    }

    fn table(&self) -> MemoryTable {
        let mut columns = vec![("id".to_string(), MemoryColumn::int32(&(0..self.rows as i32).collect::<Vec<_>>()))];
        columns.extend(self.lists.iter().map(|(name, of, lists)| (name.to_string(), MemoryColumn::text_as(Type::list(*of), lists))));
        columns.push(("x".into(), MemoryColumn::nullable(Type::Int32, &self.numbers)));
        columns.push(("p".into(), MemoryColumn::nullable(Type::Int64, &self.places)));
        columns.push(("y".into(), MemoryColumn::text(&self.texts)));
        MemoryTable::new(columns)
    }

    /// A statement that makes the same table in DuckDB, which reads lists the way that we both print them.
    fn setup(&self, directory: &Directory) -> String {
        let path = directory.0.join("t.csv");
        let mut csv = String::new();
        for row in 0..self.rows {
            write!(csv, "{row}").unwrap();
            for (_, of, lists) in &self.lists {
                match &lists[row] {
                    None => csv.push_str(",N"),
                    Some(list) => {
                        let mut text = String::new();
                        write_list(&mut text, List::new(*of, list)).unwrap();
                        write!(csv, ",\"{}\"", text.replace('"', "\"\"")).unwrap();
                    }
                }
            }
            for number in [self.numbers[row], self.places[row]] {
                write!(csv, ",{}", number.map_or("N".into(), |number| number.to_string())).unwrap();
            }
            writeln!(csv, ",{}", self.texts[row].as_ref().map_or("N".into(), |text| format!("\"{text}\""))).unwrap();
        }
        std::fs::write(&path, csv).unwrap();
        let columns: String = self.lists.iter().map(|(name, ..)| format!("{name}: 'VARCHAR', ")).collect();
        let casts: String = self.lists.iter().map(|(name, of, _)| format!("{name}::{}[] AS {name}, ", sql_type(*of))).collect();
        let options = format!("auto_detect = false, delim = ',', quote = '\"', escape = '\"', header = false, nullstr = 'N', columns = {{id: 'INTEGER', {columns} x: 'INTEGER', p: 'BIGINT', y: 'VARCHAR'}}");
        format!("CREATE TABLE t AS SELECT id, {casts} x, p, y FROM read_csv('{}', {options});\n", path.display())
    }
}

/// Columns with lists that have the same type, or values of it. All of them can be null.
struct Kind {
    lists: &'static [&'static str],
    values: &'static [&'static str],
    has_order: bool,
}

const KINDS: [Kind; 6] = [
    Kind { lists: &["a", "a2", "long", "ARRAY[x, p::INTEGER, 2]", "a[p:]", "ARRAY[x]", "n[1]"], values: &["x", "2", "a[1]", "NULL", "p::INTEGER"], has_order: true },
    Kind { lists: &["b", "b[2:p]", "ARRAY[p, id, 7]", "ARRAY[p]"], values: &["p", "x", "-1", "b[-1]"], has_order: true },
    Kind { lists: &["d", "ARRAY[d[1], d[2]]", "d[p:p]"], values: &["d[1]", "1.5::DOUBLE", "d[p]"], has_order: true },
    Kind { lists: &["s", "s2", "ARRAY[y, 'a']", "s[2:]", "m[1]", "ARRAY[lower(y), y || '-' || id, NULL]"], values: &["y", "'a'", "'a longer text with more than 12 bytes'", "s[2]", "NULL"], has_order: true },
    Kind { lists: &["n", "ARRAY[a, a2]", "ARRAY[a]", "n[2:]"], values: &["a", "a2", "n[1]", "ARRAY[1]", "ARRAY[]"], has_order: false },
    Kind { lists: &["m", "ARRAY[s, s2, NULL]", "m[p:3]"], values: &["s", "s2", "ARRAY['a']"], has_order: false },
];

fn queries(random: &mut Random) -> Vec<String> {
    let mut queries = vec![
        "SELECT * FROM t".to_string(),
        "SELECT id, ARRAY[], ARRAY[NULL], ARRAY[1, NULL], [[1], []] FROM t WHERE id < 5".into(),
        // A list with a null in it isn't null, also if that's because there's no match.
        "SELECT a.id, b.id, ARRAY[b.x], ARRAY[b.y, NULL], cardinality(ARRAY[b.a]) FROM t a LEFT JOIN t b ON a.id = b.id * 2".into(),
        "SELECT a.id, b.id FROM t a LEFT JOIN t b ON a.id = b.id * 2 WHERE cardinality(ARRAY[b.x]) = 1".into(),
        "SELECT a.id, b.id FROM t a LEFT JOIN t b ON a.id = b.id * 2 WHERE ARRAY[b.x] = ARRAY[NULL::INTEGER]".into(),
        "SELECT a.id, b.id FROM t a LEFT JOIN t b ON a.id = b.id * 2 WHERE ARRAY[b.y, 'a'] > ARRAY['b']".into(),
        "SELECT a.id, b.id FROM t a FULL JOIN t b ON a.id = b.id + 2990 WHERE ARRAY[a.x, b.x] <> ARRAY[1, 2]".into(),
        "SELECT a.id, u.v FROM t a LEFT JOIN t b ON a.id = b.id * 2, unnest(ARRAY[b.x, a.x]) u(v) WHERE a.id < 300".into(),
        "SELECT id, (SELECT cardinality(ARRAY[o.x, 1]) FROM t o WHERE o.id = t.id * 2), (SELECT count(*) FROM t o WHERE o.id = t.id * 2 AND ARRAY[o.x] = ARRAY[t.x]) FROM t".into(),
    ];
    for kind in &KINDS {
        for _ in 0..2 {
            let l = *random.pick(kind.lists);
            let r = *random.pick(kind.lists);
            let v = *random.pick(kind.values);
            let place = *random.pick(&["1", "2", "-1", "p", "x", "0", "40", "-7"]);
            let op = *random.pick(&["=", "<>", "<", "<=", ">", ">="]);
            let any = if kind.has_order { op } else { *random.pick(&["=", "<>"]) };
            // For a list that's null, DuckDB returns false or true instead of null.
            let known = |condition: String| format!("CASE WHEN {l} IS NOT NULL THEN {condition} END");
            let of = |alias: &str, expr: &str| {
                let mut words = String::new();
                let is_part = |char: char| char.is_ascii_alphanumeric() || char == '_';
                let mut rest = expr;
                while let Some(first) = rest.chars().next() {
                    let len = rest.find(|char| !is_part(char)).unwrap_or(rest.len()).max(first.len_utf8());
                    let (word, after) = rest.split_at(len);
                    let is_column = ["id", "a", "a2", "b", "d", "s", "s2", "n", "m", "long", "x", "p", "y"].contains(&word) && words.matches('\'').count() % 2 == 0;
                    write!(words, "{}{word}", if is_column { alias } else { "" }).unwrap();
                    rest = after;
                }
                words
            };
            queries.extend([
                format!("SELECT id, {l}, {l} IS NULL, cardinality({l}), len({r}), array_length({r}), array_length({l}, 1) FROM t"),
                format!("SELECT id, ({l})[{place}], ({r})[{place}], ({l})[{place}:], ({l})[:{place}], ({r})[2:{place}] FROM t"),
                format!("SELECT id, {l} = {r}, {l} <> {r}, {l} < {r}, {l} >= {r} FROM t"),
                format!("SELECT id FROM t WHERE {l} {op} {r}"),
                format!("SELECT id, {}, {} FROM t", known(format!("{v} {any} ANY({l})")), known(format!("{v} {any} ALL({l})"))),
                format!("SELECT id FROM t WHERE {v} {any} ANY({l}) AND {l} IS NOT NULL"),
                format!("SELECT id, array_contains({l}, {v}), array_position({l}, {v}) FROM t"),
                format!("SELECT id FROM t WHERE array_contains({l}, {v}) AND id % 3 > 0"),
                format!("SELECT {l} AS k, count(*), min(id), max({r}) FROM t GROUP BY k"),
                format!("SELECT {l} AS k, x, count(*), count(DISTINCT {r}) FROM t GROUP BY k, x"),
                format!("SELECT DISTINCT {l}, {r} FROM t"),
                format!("SELECT count({l}), count(DISTINCT {l}), min({l}), max({l}), min({r}) FILTER (WHERE id % 5 = 1) FROM t"),
                format!("SELECT ({l})[1] AS k, count(*), max({r}) FROM t GROUP BY 1 HAVING count(*) > 2"),
                format!("SELECT k[1], cardinality(k), c FROM (SELECT {l} AS k, count(*) AS c FROM t GROUP BY 1) g"),
                format!("SELECT id, coalesce({l}, {r}), CASE WHEN x > 1 THEN {l} ELSE {r} END, greatest({l}, {r}), least({l}, {r}), nullif({l}, {r}) FROM t"),
                format!("SELECT a.id, b.id FROM t a JOIN t b ON {} = {} WHERE a.id < 300 AND b.id < 300", of("a.", l), of("b.", r)),
                format!("SELECT a.id, b.id, {}, {} FROM t a LEFT JOIN t b ON a.id = b.id * 2 AND {} <> {}", of("a.", l), of("b.", l), of("a.", l), of("b.", r)),
                format!("SELECT a.id, b.id FROM t a JOIN t b ON {} < {} WHERE a.id < 60 AND b.id < 60", of("a.", l), of("b.", r)),
                format!("SELECT id FROM t WHERE {l} IN (SELECT {r} FROM t WHERE id < 50)"),
                format!("SELECT id FROM t WHERE {l} IN ({r}, {l}) AND x = 1"),
                format!("SELECT id, (SELECT max({}) FROM t o WHERE o.x = t.x) FROM t", of("o.", l)),
                format!("SELECT id, (SELECT {} FROM t o WHERE o.id = t.id + 3) FROM t", of("o.", l)),
                format!("SELECT {l} FROM t WHERE id % 3 = 0 UNION SELECT {r} FROM t WHERE id % 3 = 1"),
                format!("SELECT {l} FROM t EXCEPT SELECT {r} FROM t WHERE id % 3 = 1"),
                format!("SELECT id, l[1], cardinality(l) FROM (SELECT id, {l} AS l FROM t UNION ALL SELECT -id, {r} FROM t) u"),
                format!("WITH w AS (SELECT id, {l} AS l, {r} AS r FROM t WHERE id % 2 = 0) SELECT a.id, a.l, b.r, a.l[1] = b.r[1] FROM w a JOIN w b ON a.id = b.id + 2"),
                format!("SELECT id, rank() OVER (ORDER BY {l}), max({r}) OVER (PARTITION BY {l}), lag({l}) OVER (ORDER BY id) FROM t"),
                format!("SELECT id, min({l}) OVER (PARTITION BY x ORDER BY id ROWS 3 PRECEDING), first_value({r}) OVER (PARTITION BY {l} ORDER BY id) FROM t"),
            ]);
        }
    }
    queries
}

/// The same queries as in DuckDB, with all ways to filter and to group.
#[test]
fn random_lists() {
    for (seed, rows) in [(1, 3000), (2, 200)] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("lists-{seed}"));
        let data = Data::new(rows, &mut random);
        let queries = queries(&mut random);
        let expected = expected(&data.setup(&directory), &queries);
        let engines = filtering_engines().into_iter().map(|engine| ("another way to filter", engine.into())).chain(grouping_engines());
        for (kind, mut engine) in engines {
            engine.add("t", data.table());
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query}, with {kind}"), engine.query(query), expected);
            }
        }
    }
}

/// Functions of whole lists. Their values can come in any order if DuckDB says so, and then they're sorted here.
fn function_queries(random: &mut Random) -> Vec<String> {
    let mut queries = vec!["SELECT id, flatten(n), flatten(m), len(flatten(n[p:])), flatten(ARRAY[a, long, a2]) FROM t".to_string()];
    for kind in &KINDS {
        for _ in 0..4 {
            let l = *random.pick(kind.lists);
            let r = *random.pick(kind.lists);
            let v = *random.pick(&["coalesce(p, 2)", "5", "0", "id % 20"]);
            let direction = *random.pick(&["ASC", "DESC"]);
            let nulls = *random.pick(&["FIRST", "LAST"]);
            queries.extend([
                format!("SELECT id, list_sort({l}), list_sort({l}, '{direction}', 'NULLS {nulls}'), list_reverse_sort({r}), array_sort({r}, '{direction}') FROM t"),
                format!("SELECT id, list_reverse({l}), array_reverse({r}), list_sort(list_distinct({l})), list_unique({r}) FROM t"),
                // In DuckDB, a list without a value has none in common with others, and here the result is null as well.
                format!("SELECT id, list_has_any({l}, {r}), list_has_all({l}, {r}), list_has_all({r}, {l}), CASE WHEN {l} IS NOT NULL AND {r} IS NOT NULL THEN list_sort(list_intersect({l}, {r})) END FROM t"),
                format!("SELECT id, list_resize({l}, greatest({v}, 0)), list_slice({r}, 2, {v}), list_extract({l}, {v}), list_count({l}) FROM t"),
                format!("SELECT id, list_first({l}), list_last({l}), list_any_value({r}), list_min({l}), list_max({r}) FROM t"),
                format!("SELECT id FROM t WHERE list_has_any({l}, {r}) AND list_unique({l}) > 1"),
                format!("SELECT list_min({l}) AS k, count(*), max(list_max({r})), max(len(list_distinct({l}))) FROM t GROUP BY k"),
                format!("SELECT list_sort({l}) AS k, count(*) FROM t GROUP BY k ORDER BY count(*) DESC, k LIMIT 20"),
                format!("SELECT id, CASE WHEN len({l}) > 1 THEN list_max({l}) ELSE list_first({r}) END, coalesce(list_min({r}), list_last({l})) FROM t"),
                // Each value of the sorted list is where its place says.
                format!("SELECT id, ({l})[list_grade_up({l}, '{direction}')[2]], len(list_grade_up({l})) FROM t"),
            ]);
        }
    }
    for l in ["a", "a2", "long", "d", "ARRAY[p, id, 7]", "ARRAY[x, p::INTEGER, 2]", "ARRAY[x * 1.25, id]", "ARRAY[x > 1, id > 3]", "d[2:]"] {
        // The median of decimals is a decimal there.
        queries.push(format!("SELECT id, list_avg({l}::DOUBLE[]), list_median({l}::DOUBLE[]), list_median({}), list_mode(ARRAY[x, 3, 3]) FROM t", if l.contains("1.25") { "a" } else { l }));
        queries.push(format!("SELECT x, sum(list_sum({l})), max(list_avg({l}::DOUBLE[])) FROM t WHERE NOT list_contains(coalesce({l}::VARCHAR[], []), 'nan') GROUP BY x"));
        queries.push(format!("SELECT id, list_sum({l}) FROM t"));
    }
    for l in ["a", "a2", "ARRAY[p, id, 7]", "ARRAY[x * 1.25, id]"] {
        queries.push(format!("SELECT id, list_stddev_samp({l}), list_var_pop({l}), list_aggregate({l}, 'stddev_pop'), list_aggregate({l}, 'string_agg', '; ') FROM t WHERE NOT list_has_any({l}, ARRAY[2147483647, -2147483648])"));
        queries.push(format!("SELECT id, list_distance({l}, list_reverse({l})), list_dot_product({l}, {l}), list_cosine_similarity({l}, list_resize([1, 2, 3], len({l}), 4)) FROM t WHERE list_count({l}) = len({l})"));
    }
    queries.push("SELECT a.id, b.id, list_distance(a.v, b.v), list_cosine_distance(a.v, b.v) FROM (SELECT id, [id, x, 1.5]::DOUBLE[] AS v FROM t WHERE x IS NOT NULL) a JOIN (SELECT id, [x, 0.5, id]::DOUBLE[] AS v FROM t WHERE x IS NOT NULL) b ON b.id = a.id + 1".into());
    queries
}

#[test]
fn functions_of_lists() {
    for (seed, rows) in [(11, 3000), (12, 100)] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("functions-of-lists-{seed}"));
        let data = Data::new(rows, &mut random);
        let queries = function_queries(&mut random);
        let expected = expected(&data.setup(&directory), &queries);
        for (number, mut engine) in filtering_engines().into_iter().enumerate() {
            engine.add("t", data.table());
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query}, with way {number} to filter"), engine.query(query), expected);
            }
        }
    }
}

/// What DuckDB returns for all of these, apart from what a comment says.
#[test]
fn single_functions_of_lists() {
    let run = |sql: &str| engine().query(&format!("SELECT {sql}")).map(|result| result.rows.iter().next().unwrap().map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<String>>().join(" | "));
    for (sql, expected) in [
        ("list_sum([1, NULL, 2]), typeof(list_sum([1, 2])), list_sum([]), list_sum([NULL]), list_sum(NULL::INTEGER[])", "3 | BIGINT | NULL | NULL | NULL"),
        ("list_sum([1.5, 2.25]), typeof(list_sum([1.5, 2.25])), list_sum([true, false, true]), list_sum([1::REAL, 2.5::REAL]), typeof(list_sum([1::REAL]))", "3.75 | DECIMAL(38,2) | 2 | 3.5 | DOUBLE"),
        ("list_sum([9223372036854775807, -1, 1]), list_avg([9223372036854775807, 9223372036854775807])", "9223372036854775807 | 9.223372036854776e+18"),
        ("list_avg([1, NULL, 2]), list_avg([1.5, 2.5]), typeof(list_avg([1.5])), list_product([2, 3]), list_stddev_samp([1, 2, 4]), list_var_samp([1]), list_var_pop([1])", "1.5 | 2.0 | DOUBLE | 6.0 | 1.5275252316519465 | NULL | 0.0"),
        ("list_min([3, NULL, 1]), typeof(list_min([3::BIGINT])), list_max(['b', 'a', NULL]), list_min([[2], [1, 5], [1]]), list_max([[2], [1, 5], NULL]), list_min([])", "1 | BIGINT | b | [1] | [2] | NULL"),
        ("list_max(['nan'::DOUBLE, 1.0]), list_min(['nan'::DOUBLE, 1.0]), list_min([DATE '2024-01-02', DATE '2023-05-06']), list_max([true, false])", "nan | 1.0 | 2023-05-06 | true"),
        ("list_count([1, NULL, 2]), list_count([]), list_count(NULL::INTEGER[]), list_any_value([NULL, 1, 2]), list_first([NULL, 1]), list_last([1, NULL])", "2 | 0 | NULL | 1 | NULL | NULL"),
        ("list_median([1, 2, 3, 4]), list_median([1, NULL, 3]), list_median(['a', 'b', 'c']), list_median([DATE '2024-01-01', DATE '2024-01-04']), list_median([])", "2.5 | 2.0 | b | 2024-01-02 12:00:00 | NULL"),
        ("list_mode([1, 2, 2, NULL, NULL, NULL]), list_mode([]), list_mode(['b', 'a', 'b']), list_mode([[1], [2], [2]])", "2 | NULL | b | [2]"),
        ("list_unique([1, 1, NULL, 2]), list_unique([]), list_unique(NULL::INTEGER[]), list_unique([[1], [1], [2]])", "2 | 0 | NULL | 2"),
        // As in PostgreSQL, which DuckDB doesn't have.
        ("array_remove([1, 2, 1, NULL], 1), array_remove([1, NULL], NULL), array_remove([1, 1], 1), array_remove(NULL::INTEGER[], 1), array_remove(['a', 'b'], 'b')", "[2, NULL] | [1] | [] | NULL | [a]"),
        ("array_replace([1, 2, 1, NULL], 1, 5), array_replace([1, NULL], NULL, 0), array_replace(['a', 'b'], 'b', NULL)", "[5, 2, 5, NULL] | [1, 0] | [a, NULL]"),
        ("array_positions([1, 2, 1], 1), array_positions([1, NULL, NULL], NULL), array_positions([1], 2), array_positions(NULL::INTEGER[], 1)", "[1, 3] | [2, 3] | [] | NULL"),
        ("list_string_agg([1, 2]), list_aggregate([1, 2, 3], 'string_agg', '|'), list_aggregate([NULL::VARCHAR], 'string_agg', ',')", "1,2 | 1|2|3 | NULL"),
        ("list_aggregate([1, 2, 3], 'sum'), list_aggr([1, 2], 'avg'), array_aggregate([1, 2], 'max'), list_aggregate([1, 2, 2], 'mode'), list_bool_and([true, false]), list_bool_or([true, NULL])", "6 | 1.5 | 2 | 2 | false | true"),
        ("list_sort([3, NULL, 1, 2]), list_sort([3, 1, 2], 'DESC'), list_sort([3, NULL, 1], 'ASC', 'NULLS FIRST'), list_reverse_sort([3, NULL, 1]), list_reverse_sort([3, NULL, 1], 'NULLS FIRST')", "[1, 2, 3, NULL] | [3, 2, 1] | [NULL, 1, 3] | [3, 1, NULL] | [NULL, 3, 1]"),
        ("list_sort(['b', 'a', 'B', 'ab']), list_sort([]), list_sort([[2], [1, 5], [], [1], NULL]), list_sort(['nan'::DOUBLE, 1.0, 'infinity'::DOUBLE, -1.0])", "[B, a, ab, b] | [] | [[], [1], [1, 5], [2], NULL] | [-1.0, 1.0, inf, nan]"),
        ("list_grade_up([30, 10, NULL, 20]), list_grade_up([30, 10, 20], 'DESC'), list_grade_up(['b', 'a', NULL, 'c'], 'DESC'), list_grade_up([[2], [1]]), typeof(list_grade_up([1]))", "[2, 4, 1, 3] | [1, 3, 2] | [4, 1, 2, 3] | [2, 1] | BIGINT[]"),
        ("list_reverse([1, NULL, 3]), array_reverse(['a', 'b']), list_reverse([]), list_reverse([[1], NULL, [2, 3]]), array_sort([3, NULL, 1])", "[3, NULL, 1] | [b, a] | [] | [[2, 3], NULL, [1]] | [1, 3, NULL]"),
        ("list_sort(list_distinct([1, NULL, 1, 2])), list_distinct([]), list_distinct([NULL])", "[1, 2] | [] | []"),
        // A null in both lists isn't something that they have in common.
        ("list_has_any([1, 2], [2, 3]), list_has_any([1, NULL], [NULL]), list_has_any([], [1]), list_has_any([1, 2], [2.0]), list_has_any(['a'], ['b', 'a'])", "true | false | false | true | true"),
        ("list_has_all([1, 2, 3], [2, 3]), list_has_all([1, NULL], [1, NULL]), list_has_all([1], []), list_has_all([1, 2], NULL), list_has_all(['a', 'b'], ['b', 'c'])", "true | true | true | NULL | false"),
        ("list_sort(list_intersect([1, 1, 2, 3], [1, 3, 5])), list_intersect([1, NULL], [NULL]), list_intersect([[1], [2]], [[2]])", "[1, 3] | [] | [[2]]"),
        ("list_resize([1, 2], 4), list_resize([1, 2, 3], 2), list_resize([1, 2], 4, 0), list_resize(['a', 'b'], 3, 'z'), list_resize([1, 2], 0)", "[1, 2, NULL, NULL] | [1, 2] | [1, 2, 0, 0] | [a, b, z] | []"),
        ("flatten([[1, 2], NULL, [3, NULL], []]), flatten([[[1]], [[2]]]), flatten([['a', 'bb'], [NULL], ['ccc']]), flatten([[]])", "[1, 2, 3, NULL] | [[1], [2]] | [a, bb, NULL, ccc] | []"),
        ("list_slice([1, 2, 3], 1, 2), list_extract([1, 2], 1), list_element([1, 2], 2), array_extract([1, 2], -1), array_pop_back([1, 2]), array_pop_front([1, 2])", "[1, 2] | 1 | 2 | 2 | [1] | [2]"),
        ("list_concat([1], [2], [3]), list_concat([1], NULL), list_concat([1])", "[1, 2, 3] | [1] | [1]"),
        ("list_dot_product([1.0::DOUBLE, 2.0], [3.0, 4.0]), list_inner_product([1, 2], [3, 4]), list_negative_inner_product([1.0], [2.0]), list_dot_product([], [])", "11.0 | 11.0 | -2.0 | 0.0"),
        ("list_cosine_similarity([1.0::DOUBLE, 2.0], [3.0, 4.0]), list_distance([1, 2, 3], [4, 6, 3]), list_cosine_distance([1, 0], [1, 0]), list_cosine_similarity([0.0], [1.0]), list_cosine_similarity([], [])", "0.9838699100999074 | 5.0 | 0.0 | nan | NULL"),
        ("typeof(list_distance([1.0::REAL], [2.0])), typeof(list_distance([1.0], [2.0])), typeof(list_distance([1.0::REAL], [2.0::DOUBLE]))", "FLOAT | DOUBLE | DOUBLE"),
        // Embeddings have such numbers. In DuckDB, they make all of it a `DOUBLE`. But what's too large for a `REAL` still works.
        ("typeof(list_distance([1.0::REAL], ([-1.2e-05]))), typeof(list_distance([2e-05, 3], [1.0::REAL, 2])), list_dot_product([1.0::REAL], [-1.2e-05])", "FLOAT | FLOAT | -1.2e-05"),
        ("typeof(list_distance([1.0::REAL], [1.2e-05]::DOUBLE[])), typeof(list_distance([1.0::REAL], [1.2e-05::DOUBLE])), typeof(list_distance([1.5], [1.2e-05])), list_distance([0.0::REAL], [1e39])", "DOUBLE | DOUBLE | DOUBLE | 1e+39"),
    ] {
        assert_eq!(run(sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected, "{sql}");
    }
    for (sql, expected) in [
        // DuckDB has 128 bits for this.
        ("list_sum([9223372036854775807, 1])", "the sum of a list doesn't fit in 64 bits"),
        ("list_distance([1.0, 2.0], [3.0])", "both vectors need the same length"),
        ("list_dot_product([1, NULL], [1, 2])", "a vector can't have nulls in it"),
        ("list_distance([1.5::REAL, 2], [1, NULL])", "a vector can't have nulls in it"),
        ("list_cosine_distance([1, NULL], [NULL, 2])", "a vector can't have nulls in it"),
        // Also if they have different lengths.
        ("list_distance([1, NULL], [1, 2, 3])", "a vector can't have nulls in it"),
        ("list_cosine_similarity([1.5::REAL, 2, 3], [NULL, 1])", "a vector can't have nulls in it"),
        ("list_dot_product([1.5::REAL, 2], [1])", "both vectors need the same length"),
    ] {
        let error = run(sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
        let of_rows = sql.replacen("([", "([x, ", 1).replace("], [", "], [x, ");
        let error = run(&format!("max(v) FROM (SELECT {of_rows} AS v FROM (VALUES (0), (NULL)) AS t(x)) AS u")).unwrap_err().to_string();
        assert!(error.contains(expected), "{of_rows}: {error}");
    }
    for sql in ["list_sum(['a'])", "list_sort([1], 'sideways')", "list_sort([1], 'ASC', 'NULLS')", "list_sort(5)", "list_min('a')", "flatten([1])", "list_aggregate([1], 'nothing')", "list_nothing([1])", "list_has_any([1], ['a', 'b'])", "list_distance(['a'], ['b'])", "list_sort([INTERVAL '1 month'])"] {
        assert!(run(sql).is_err(), "{sql}: {:?}", run(sql));
    }
}

/// A calculation with the value of a list, which has this type, or with other columns. `names` are those of lambdas around it whose values are numbers.
fn lambda_body(ty: Type, names: &[String], depth: usize, random: &mut Random) -> String {
    let own = names.last().expect("there's one").clone();
    let number = |random: &mut Random| match random.below(7) {
        0 => "x".to_string(),
        1 => "coalesce(p, 1)::INTEGER".into(),
        2 => format!("{}", random.below(5)),
        3 => "len(s)".into(),
        // One of an outer lambda.
        _ => random.pick(names).clone(),
    };
    if depth == 0 {
        return match ty {
            Type::Text => own,
            _ => number(random),
        };
    }
    let mut inner = || lambda_body(ty, names, depth - 1, random);
    let (a, b) = (inner(), inner());
    match (ty, random.below(9)) {
        (Type::Text, 0) => format!("upper({a})"),
        (Type::Text, 1) => format!("{a} || '-' || {b}"),
        (Type::Text, 2) => format!("replace({a}, 'a', coalesce(y, '?'))"),
        (Type::Text, 3) => format!("CASE WHEN length({a}) > 2 THEN {b} ELSE '!' END"),
        (Type::Text, 4) => format!("left({a}, 3)"),
        (Type::Text, 5) => format!("coalesce({a}, {b} || y, 'none')"),
        (Type::Text, 6) => format!("{a} || id"),
        (Type::Text, _) => format!("greatest({a}, y)"),
        (_, 0 | 1) => format!("({a}) % 1000 + ({b}) % 1000"),
        (_, 2) => format!("({a}) % 100 * (({b}) % 100)"),
        (_, 3) => format!("CASE WHEN {a} > {b} THEN {a} ELSE x END"),
        (_, 4) => format!("coalesce({a}, {b})"),
        (_, 5) => format!("greatest({a}, {b})"),
        (_, 6) => format!("abs(({a}) % 77) - id"),
        (_, 7) => format!("nullif({a}, {b})"),
        // A lambda within another one.
        _ => format!("len(list_filter(a2, lambda {own}{own}: {own}{own} > {a}))"),
    }
}

fn lambda_queries(random: &mut Random) -> Vec<String> {
    let mut queries: Vec<String> = [
        "SELECT id, list_transform(a, lambda v, i: v % 100 * i), list_transform(s, lambda v, i: i), list_filter(a, lambda v, i: i > 1), list_filter(b, lambda v, i: i % 2 = x % 2) FROM t",
        "SELECT id, [v % 100 + 1 for v in a], [v % 100 + i for v, i in a if v > 0], [upper(v) for v in s if v <> 'a'], [[w % 100 + v % 100 for w in a2] for v in a if v < 3] FROM t",
        "SELECT id, list_transform(n, lambda l: list_sum(l)), list_transform(n, lambda l: list_transform(l, lambda v: v % 100 + len(l) + x)), list_filter(n, lambda l: len(l) > 1) FROM t",
        "SELECT id, list_transform(m, lambda l: list_filter(l, lambda v: v = y)), list_transform(a, lambda v: s), list_transform(a, lambda v: [v, id]) FROM t",
        // Only values that pass the filter are calculated.
        "SELECT id, list_transform(list_filter(a, lambda v: v <> 0), lambda v: 100 // v), list_filter(list_transform(a, lambda v: v % 100 * 2), lambda v: v > 2) FROM t",
        "SELECT id, list_transform(list_filter(a, lambda v: v > 0), lambda v, i: v % 100 * 10 + i), list_transform(list_transform(a, lambda v, i: v % 100 + i), lambda v, i: v * i) FROM t",
        "SELECT id, list_sum(list_transform(a, lambda v: v % 1000 * (v % 1000))), list_max(list_filter(s, lambda v: v < 'b')), list_sort(list_transform(s, lambda v: length(v))) FROM t",
        // Very long lists, whose values need several batches.
        "SELECT id, list_transform(long, lambda v: v % 100 * 2 + x), list_filter(long, lambda v, i: v = 1 AND i % 7 < 3), list_transform(long, lambda v: 'a text for the number ' || v) FROM t",
        "SELECT id, len(list_filter(long, lambda v: v IS NULL)), len(list_filter(long, lambda v: v > x)), list_filter(long, lambda v: false), list_filter(long, lambda v: NULL) FROM t",
        "SELECT x, sum(list_sum(list_transform(a, lambda v: v % 100))), max(list_transform(s, lambda v: v || '!')) FROM t GROUP BY x",
        "SELECT id FROM t WHERE len(list_filter(a, lambda v: v = x)) > 0",
        "SELECT x, list_transform(array_agg(id ORDER BY id), lambda v: v + count(*)) FROM t WHERE id < 100 GROUP BY x",
        "SELECT a.id, list_transform(a.a, lambda v: v = b.x) FROM t a LEFT JOIN t b ON a.id = b.id * 2",
        "SELECT list_transform(a, lambda v: v IS NULL) AS k, count(*) FROM t GROUP BY k",
        "SELECT id, list_transform(d, lambda v: v * 2), list_transform(d, lambda v: v::VARCHAR), list_filter(d, lambda v: v > 1) FROM t",
        "SELECT id, list_transform([1, 2, 3], lambda v: v * x), list_filter([1, 2, 3], lambda v: v >= x), list_filter(ARRAY[x, p::INTEGER, 5], lambda v: v > 2), list_transform([1, 2], lambda v: v + 1) FROM t",
        "SELECT id, (SELECT list_transform(o.a, lambda v: v % 100 + t.x) FROM t o WHERE o.id = t.id + 1) FROM t",
        "SELECT id, CASE WHEN x > 1 THEN list_transform(a, lambda v: v // (x - 1)) END, coalesce(list_filter(a, lambda v: v > 1), list_transform(a2, lambda v: v % 100 + 1)) FROM t",
    ].map(String::from).into();
    queries.extend([
        "SELECT id, list_reduce(a, lambda r, v: r + v % 100, 0), list_reduce(s, lambda r, v: r || v, ''), list_reduce(a, lambda r, v, i: r % 1000 * 2 + v % 100 * i, x), list_reduce(s, lambda r, v, i: r || i, y) FROM t",
        "SELECT id, list_reduce(a, lambda r, v: r % 1000 + v % 1000) FROM t WHERE len(a) > 0",
        "SELECT id, list_reduce(s, lambda r, v: v || '-' || r) FROM t WHERE len(s) > 0",
        "SELECT id, list_reduce(d, lambda r, v: greatest(r, v)), list_reduce(d, lambda r, v: r + coalesce(v, 0), 0.5) FROM t WHERE len(d) > 0",
        "SELECT id, list_reduce(long, lambda r, v: (r % 1000 + coalesce(v, 1) % 1000) * 3, 1), list_reduce(long, lambda r, v: CASE WHEN length(r) > 20 THEN right(r, 7) ELSE r || v || 'x' END, 'a longer text for start') FROM t",
        "SELECT x, sum(list_reduce(a, lambda r, v: r + v % 100, 0)), max(list_reduce(s, lambda r, v: greatest(r, v), '')) FROM t GROUP BY x",
        "SELECT id, list_reduce(n, lambda r, l: r + len(l), 0), list_transform(n, lambda l: list_reduce(l, lambda r, v: r + v % 100 + x, len(l))) FROM t",
        "SELECT id, list_reduce(list_filter(a, lambda v: v > 0), lambda r, v: r * (v % 1000) % 1000, 1), list_reduce(list_transform(a, lambda v: v % 10), lambda r, v: r + v / 4, 0) FROM t",
        "SELECT id, CASE WHEN len(a) > 0 THEN list_reduce(a, lambda r, v: r % 1000 - v % 1000) ELSE -1 END FROM t WHERE x IS NOT NULL",
    ].map(String::from));
    for _ in 0..40 {
        let (list, ty) = *random.pick(&[("a", Type::Int32), ("a2", Type::Int32), ("long", Type::Int32), ("a[2:]", Type::Int32), ("n[1]", Type::Int32), ("s", Type::Text), ("m[1]", Type::Text), ("ARRAY[y, 'b', NULL]", Type::Text), ("b", Type::Int64)]);
        let names = ["v".to_string()];
        let (first, second, third) = (lambda_body(ty, &names, 2, random), lambda_body(ty, &names, 1, random), lambda_body(ty, &names, 1, random));
        let limit = if ty == Type::Text { "'b'" } else { "1" };
        queries.extend([
            format!("SELECT id, list_transform({list}, lambda v: {first}), list_filter({list}, lambda v: ({second}) > {limit}) FROM t"),
            format!("SELECT id, list_filter(list_transform({list}, lambda v: {second}), lambda v: ({third}) < {limit}), list_transform(list_filter({list}, lambda v: ({third}) <> {limit}), lambda v: {first}) FROM t"),
            format!("SELECT id, list_transform(list_transform({list}, lambda v: {second}), lambda v: {first}) FROM t WHERE id % 3 = 1"),
            // A text such as `NULL` would be the same as null in the results.
            format!("SELECT id, list_reduce({list}, lambda r, v: CASE WHEN v IS NULL THEN r ELSE {second} END, {}) || '.' FROM t", if ty == Type::Text { "y" } else { "x" }),
            format!("SELECT max(list_max(list_transform({list}, lambda v: {first}))) || '.', count(DISTINCT list_filter({list}, lambda v: ({second}) = {limit})) FROM t GROUP BY id % 10"),
        ]);
    }
    queries
}

#[test]
fn lambdas() {
    for (seed, rows) in [(21, 3000), (22, 100)] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("lambdas-{seed}"));
        let data = Data::new(rows, &mut random);
        let queries = lambda_queries(&mut random);
        let expected = expected(&data.setup(&directory), &queries);
        for (number, mut engine) in filtering_engines().into_iter().enumerate() {
            engine.add("t", data.table());
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query}, with way {number} to filter"), engine.query(query), expected);
            }
        }
    }
}

/// What a lambda can be, and what it can't.
#[test]
fn single_lambdas() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![
        ("a".into(), MemoryColumn::text_as(Type::list(Type::Int32), &[Some(list_of(Type::Int32, &[Some(Item::Number(1)), None, Some(Item::Number(3))])), None, Some(list_of(Type::Int32, &[])), Some(list_of(Type::Int32, &[Some(Item::Number(0))]))])),
        ("x".into(), MemoryColumn::int32(&[10, 20, 0, 40])),
        ("j".into(), MemoryColumn::text(&[Some(r#"{"b": 5}"#); 4])),
    ]));
    let run = |sql: &str| engine.query(sql).map(|result| result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<String>>().join(" ")).collect::<Vec<_>>().join(" | "));
    for (sql, expected) in [
        ("list_transform(a, lambda x: x + 1)", "[2, NULL, 4] | NULL | [] | [1]"),
        // The arrow of older versions, and the other names.
        ("list_transform(a, x -> x + 1)", "[2, NULL, 4] | NULL | [] | [1]"),
        ("array_apply(a, (v, i) -> i)", "[1, 2, 3] | NULL | [] | [1]"),
        ("apply(a, v -> v * x), array_filter(a, v -> v > 0), filter(a, V -> v IS NULL)", "[10, NULL, 30] [1, 3] [NULL] | NULL NULL NULL | [] [] [] | [0] [] []"),
        // For everything else, an arrow is about JSON.
        ("j::JSON->'b', list_transform(a, v -> j::JSON->'b')", "5 [5, 5, 5] | 5 NULL | 5 [] | 5 [5]"),
        ("[v for v in a if v IS NOT NULL], [x for x in a], [1 for v in a]", "[1, 3] [1, NULL, 3] [1, 1, 1] | NULL NULL NULL | [] [] [] | [0] [0] [1]"),
        // Its place is the one in the old list.
        ("[i for v, i in a if v = 3]", "[3] | NULL | [] | []"),
        ("x * 2 AS y, list_transform(a, lambda v: v + y)", "20 [21, NULL, 23] | 40 NULL | 0 [] | 80 [80]"),
        ("x AS w, list_transform(a, lambda x: w)", "10 [10, 10, 10] | 20 NULL | 0 [] | 40 [40]"),
        ("(SELECT max(x) FROM t) AS m, list_transform(a, lambda v: v + m), list_reduce(a, lambda r, v: greatest(r, v, m), 0)", "40 [41, NULL, 43] 40 | 40 NULL NULL | 40 [] 0 | 40 [40] 40"),
        ("list_transform(a, lambda v: v + sum(x::DECIMAL(10, 2)) OVER ())", "[71.00, NULL, 73.00] | NULL | [] | [70.00]"),
        // Only values that are there can fail.
        ("list_transform(a, lambda v: 100 // x)", "[10, 10, 10] | NULL | [] | [2]"),
        ("list_filter(a, lambda v: v)", "[1, 3] | NULL | [] | []"),
        ("list_transform(a, lambda v: v::VARCHAR::DECIMAL(38, 2))", "[1.00, NULL, 3.00] | NULL | [] | [0.00]"),
        ("list_transform([1, 2], lambda v: v / 2), list_transform([], lambda v: 1), list_filter([1, NULL, 3], lambda v: v > 1), list_transform(NULL, lambda v: 1)", "[0.5, 1.0] [] [3] NULL | [0.5, 1.0] [] [3] NULL | [0.5, 1.0] [] [3] NULL | [0.5, 1.0] [] [3] NULL"),
        ("list_reduce(a, lambda r, v: r + v, 0), list_reduce(list_filter(a, v -> v > 0), lambda r, v: r * 10 + v, x), list_reduce([1, 2, 3], lambda r, v, i: r + v * i), list_reduce([], lambda r, v: r + v, x)", "NULL 1013 14 10 | NULL NULL 14 20 | 0 0 14 0 | 0 40 14 40"),
        ("list_reduce(['a', 'b'], lambda r, v: r || v || x), typeof(list_reduce([1, 2], lambda r, v: r / v)), list_reduce([3, 2], (r, v) -> r / v)", "ab10 DOUBLE 1.5 | ab20 DOUBLE 1.5 | ab0 DOUBLE 1.5 | ab40 DOUBLE 1.5"),
        ("len(list_filter(range(1, 100001), lambda v: v % 7 = 0)), list_sum(list_transform(range(1, 5001), lambda v: v * x))", "14285 125025000 | 14285 250050000 | 14285 0 | 14285 500100000"),
    ] {
        assert_eq!(run(&format!("SELECT {sql} FROM t")).unwrap_or_else(|error| panic!("{sql}: {error}")), expected, "{sql}");
    }
    for sql in [
        "list_transform(a, 5)", "list_transform(a, lambda v: w)", "list_transform(a)", "list_transform(5, lambda v: v)", "list_transform(a, lambda v: (SELECT max(x) FROM t))", "list_transform(a, lambda u, v, w: u)",
        "list_reduce(a, lambda r, v: r + v)", "list_reduce(a, lambda v: v)", "list_filter(a, lambda v: 'a')", "lambda v: v", "list_transform(a, lambda v: 100 // v)", "abs(lambda v: v)", "list_transform(a, lambda v: v + 12345678901234567890.5)", "list_transform(a, lambda v: TRY_CAST(v::VARCHAR AS DECIMAL(38, 2)))", "[v for v]", "[v for in a]",
    ] {
        assert!(run(&format!("SELECT {sql} FROM t")).is_err(), "{sql}: {:?}", run(&format!("SELECT {sql} FROM t")));
    }
}

/// Lists as the keys of a sort, in both directions and with nulls at both ends.
#[test]
fn sorted_by_lists() {
    let mut random = Random(7);
    let directory = Directory::new("sorted-lists");
    let data = Data::new(2500, &mut random);
    let mut queries = vec!["SELECT DISTINCT n[1] FROM t ORDER BY 1".to_string(), "SELECT DISTINCT n[1], x FROM t ORDER BY x DESC, n[1] LIMIT 30".into()];
    for kind in &KINDS {
        for _ in 0..6 {
            let (l, r) = (*random.pick(kind.lists), *random.pick(kind.lists));
            let mut end = || format!("{} {}", random.pick(&["", "DESC"]), random.pick(&["", "NULLS FIRST", "NULLS LAST"]));
            let (first, second) = (end(), end());
            queries.extend([
                format!("SELECT id, {l} FROM t ORDER BY {l} {first}, id"),
                format!("SELECT {l}, id, {r} FROM t ORDER BY x, {l} {first}, {r} {second}, id LIMIT 100"),
                format!("SELECT id FROM t WHERE x > 0 ORDER BY {l} {first}, id DESC LIMIT 20 OFFSET 7"),
                format!("SELECT {l} AS k, count(*) FROM t GROUP BY k ORDER BY k {first}"),
                format!("SELECT DISTINCT {l} FROM t ORDER BY {l} {second} LIMIT 30"),
            ]);
        }
    }
    let expected = results(&data.setup(&directory), &queries);
    for (kind, mut engine) in sorting_engines() {
        engine.add("t", data.table());
        for (query, expected) in queries.iter().zip(&expected) {
            let ours = engine.query(query).unwrap_or_else(|error| panic!("{query}: {error}"));
            assert!(cells(&ours) == *expected.as_ref().unwrap(), "{query}, with {kind}");
        }
    }
}

/// `array_agg` in all its forms, and `unnest` in `FROM` and in `SELECT`.
#[test]
fn lists_from_rows_and_back() {
    for (seed, rows) in [(1, 3000), (2, 150)] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("lists-and-rows-{seed}"));
        let data = Data::new(rows, &mut random);
        let mut queries: Vec<String> = vec![
            "SELECT array_agg(id) FROM t WHERE id < 0".into(),
            "SELECT array_agg(id ORDER BY id) FROM t".into(),
            "SELECT x, array_agg(id ORDER BY id) FILTER (WHERE id % 7 = 3) FROM t GROUP BY x".into(),
            "SELECT u.x, count(*) FROM unnest([1, 2, 2, NULL]) AS u(x) GROUP BY u.x".into(),
            // The list is the same everywhere, but it has a name.
            "SELECT id, v FROM t, (SELECT [1, 2] AS l), unnest(l) AS u(v) WHERE id < 50".into(),
            "SELECT v FROM (SELECT 3 AS n), unnest([n, 7]) AS u(v)".into(),
            "SELECT id, v FROM (SELECT [1, 2] AS l) AS c JOIN t ON t.id < 50 JOIN unnest(c.l) AS u(v) ON v < t.id".into(),
            "SELECT id, v, o FROM t, unnest(a) WITH ORDINALITY AS u(v, o)".into(),
            "SELECT id, v, o FROM t LEFT JOIN LATERAL unnest(a) WITH ORDINALITY AS u(v, o) ON true".into(),
            "SELECT id, unnest(a), unnest(s) FROM t".into(),
            "SELECT id, unnest(n) FROM t WHERE id % 3 = 1".into(),
            // More values than a batch has.
            "SELECT id, upper(unnest(s)) || '!' FROM t".into(),
            "SELECT id, length(v), len(w) FROM t, unnest(s) u(v), unnest(n) o(w)".into(),
            // Lists that are null because something else is.
            "SELECT id, v FROM t, unnest(long[p:]) u(v)".into(),
            "SELECT id, v FROM t, unnest(s[x:p]) u(v)".into(),
            // Subqueries before and after it that refer to the same rows.
            "SELECT t.id, l.c, v, (SELECT count(*) FROM t o WHERE o.x = t.x AND o.id % 2 = 0) FROM t, LATERAL (SELECT count(*) AS c FROM t o WHERE o.x = t.x) l, unnest(t.a) u(v) WHERE t.id < 500".into(),
            "SELECT t.id, v FROM t, LATERAL (SELECT count(*) AS c FROM t o WHERE o.x = t.x) l, unnest(t.a) u(v) WHERE v < (SELECT avg(o.x) FROM t o WHERE o.p = t.p) AND t.id < 900".into(),
            "SELECT t.id, m.x, l.c, v, (SELECT count(*) FROM t o WHERE o.x = m.x AND o.id % 2 = 0) FROM t JOIN t m ON m.id = t.id * 2, LATERAL (SELECT count(*) AS c FROM t o WHERE o.x = m.x) l, unnest(t.a) u(v) WHERE t.id < 500".into(),
            "SELECT id, unnest(unnested) FROM (SELECT id, unnest(n) AS unnested FROM t) u".into(),
            "SELECT id, v FROM t LEFT JOIN LATERAL unnest(a) AS u(v) ON true".into(),
            "SELECT t.id, v, o.y FROM t CROSS JOIN unnest(t.a) AS u(v) JOIN t o ON o.id = v::BIGINT + 5".into(),
            "SELECT v, count(*), sum(id), min(y) FROM t, unnest(b) u(v) GROUP BY v".into(),
            "SELECT count(*), sum(v), min(v), max(v), count(DISTINCT v) FROM t, unnest(long) u(v)".into(),
            "SELECT id, (SELECT max(v) FROM unnest(t.a) u(v)), (SELECT count(*) FROM unnest(t.s) u(v) WHERE v > 'a') FROM t".into(),
            "SELECT id FROM t WHERE x IN (SELECT unnest(a))".into(),
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM unnest(t.a) u(v) WHERE v > t.x)".into(),
            "SELECT id, unnest(a) AS v FROM t ORDER BY v DESC, id LIMIT 50".into(),
            "SELECT DISTINCT unnest(s) FROM t".into(),
            "SELECT x, unnest(array_agg(id ORDER BY id)) FROM t WHERE id < 500 GROUP BY x".into(),
            "SELECT id, unnest(a)::BIGINT + 1, upper(unnest(s)) || '!', x FROM t WHERE id % 5 = 2".into(),
            "SELECT id, v FROM (SELECT id, unnest(long) AS v FROM t) u WHERE v > 2 AND id % 11 = 0".into(),
            "SELECT id, array_agg(v ORDER BY v DESC) FROM t, unnest(a) u(v) GROUP BY id".into(),
            "SELECT id, array_agg(v ORDER BY o) = a FROM t, unnest(a) WITH ORDINALITY u(v, o) GROUP BY id, a".into(),
            "SELECT v, id FROM t, unnest(d) u(v) WHERE v = 1.5 OR v IS NULL".into(),
            // Each round has the values of the lists from the one before.
            "WITH RECURSIVE r(n, l) AS (SELECT 1, [2, 3] UNION ALL SELECT v, [v * 2, v * 2 + 1] FROM r, unnest(r.l) AS u(v) WHERE v < 300) SELECT n, l FROM r".into(),
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT u.v FROM r, unnest([r.n * 2 % 101, r.n * 3 % 101, NULL]) AS u(v)) SELECT count(*), sum(n) FROM r".into(),
            "WITH RECURSIVE r(id, path) AS (SELECT id, [id] FROM t WHERE id % 50 = 1 UNION ALL SELECT (r.id * 7 + 3) % 60, list_append(path, (r.id * 7 + 3) % 60) FROM r WHERE NOT (r.id * 7 + 3) % 60 = ANY(path)) SELECT id, path FROM r".into(),
            "WITH RECURSIVE r(n, l) AS (SELECT 1, [2, 3] UNION ALL SELECT v, [v * 2, v * 3] FROM (SELECT DISTINCT u.v FROM r, unnest(r.l) AS u(v) WHERE v < 300) d) SELECT n, l FROM r".into(),
            "WITH RECURSIVE r(n, l) AS (SELECT 1, [2, 3] UNION ALL SELECT t.id, [t.id * 2, t.id * 3] FROM (SELECT DISTINCT u.v FROM r, unnest(r.l) AS u(v) WHERE v < 300) d JOIN t ON t.id = d.v) SELECT n, l FROM r".into(),
            "WITH RECURSIVE r(l) AS (SELECT array_agg(id ORDER BY id) FROM t WHERE id < 20 UNION ALL SELECT l[2:] FROM r WHERE len(l) > 0) SELECT u.v, count(*) FROM r, unnest(r.l) AS u(v) GROUP BY u.v".into(),
        ];
        for column in ["id", "x", "p", "y", "a", "s", "d[1]", "x > 1", "n", "'a longer text for number ' || id", "x * 1.5::DOUBLE", "DATE '2020-01-01' + x"] {
            queries.extend([
                format!("SELECT x, array_agg({column} ORDER BY id) FROM t GROUP BY x"),
                format!("SELECT id % 1000 AS k, array_agg({column} ORDER BY y DESC, id), count(*) FROM t GROUP BY k"),
                format!("SELECT x, array_agg(DISTINCT {column} ORDER BY {column}), array_agg(DISTINCT {column} ORDER BY {column} DESC NULLS FIRST) FROM t GROUP BY x"),
                format!("SELECT y, cardinality(array_agg(DISTINCT {column})), cardinality(array_agg({column})), max(id) FROM t GROUP BY y"),
                format!("SELECT array_agg({column} ORDER BY id) FILTER (WHERE id % 3 = 0) FROM t"),
                format!("SELECT x, p, array_agg({column} ORDER BY id) FROM t GROUP BY ROLLUP (x, p)"),
                format!("SELECT id, array_agg({column}) OVER (PARTITION BY x, p) = array_agg({column}) OVER (PARTITION BY x, p) FROM t"),
                format!("SELECT k, l[1], l[-1] FROM (SELECT x AS k, array_agg({column} ORDER BY id) AS l FROM t GROUP BY x) g"),
                format!("SELECT g.k, u.v FROM (SELECT x AS k, array_agg({column} ORDER BY id) AS l FROM t WHERE id < 100 GROUP BY x) g, unnest(g.l) u(v)"),
            ]);
        }
        let expected = expected(&data.setup(&directory), &queries);
        let engines = filtering_engines().into_iter().map(|engine| ("another way to filter", engine.into())).chain(grouping_engines());
        for (kind, mut engine) in engines {
            engine.add("t", data.table());
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query}, with {kind}"), engine.query(query), expected);
            }
        }
    }
}

/// `ARRAY(SELECT ...)`, and what's collected from subqueries that are sorted.
#[test]
fn lists_from_subqueries() {
    let mut random = Random(7);
    let directory = Directory::new("lists-from-subqueries");
    let data = Data::new(2000, &mut random);
    let mut queries: Vec<String> = [
        "SELECT ARRAY(SELECT id FROM t WHERE id < 0)",
        "SELECT ARRAY(SELECT id FROM t ORDER BY id DESC)",
        "SELECT ARRAY(SELECT id + 1 FROM t WHERE x = 2 ORDER BY y, id LIMIT 20 OFFSET 3)",
        "SELECT ARRAY(SELECT DISTINCT x FROM t ORDER BY x DESC)",
        "SELECT ARRAY(SELECT x FROM t GROUP BY x ORDER BY count(*), x)",
        "SELECT ARRAY(SELECT count(*) FROM t GROUP BY x HAVING x > 2 ORDER BY x)",
        "SELECT ARRAY(SELECT row_number() OVER (ORDER BY id) FROM t WHERE id < 50 ORDER BY 1)",
        "SELECT ARRAY(SELECT x FROM t WHERE id < 5 UNION ALL SELECT id FROM t WHERE id < 3 ORDER BY 1)",
        "SELECT ARRAY(SELECT * FROM (SELECT x FROM t WHERE id < 30 ORDER BY id) ORDER BY 1 NULLS FIRST)",
        "SELECT ARRAY(SELECT x AS number FROM t WHERE id < 30 ORDER BY number, id)",
        "SELECT ARRAY(WITH w AS (SELECT s, id FROM t WHERE id % 100 = 3) SELECT s FROM w ORDER BY id)",
        "SELECT id, ARRAY(SELECT o.id FROM t o WHERE o.x = t.x AND o.id < t.id ORDER BY o.id DESC LIMIT 3) FROM t WHERE id < 200",
        "SELECT id, ARRAY(SELECT o.id FROM t o WHERE o.x = t.x AND o.id < 100 ORDER BY o.y, o.id) FROM t WHERE id < 200",
        "SELECT id, len(ARRAY(SELECT o.s FROM t o WHERE o.p = t.p AND o.x > 2)) FROM t",
        "SELECT id, ARRAY(SELECT v FROM unnest(a) u(v) WHERE v > 1 ORDER BY v), ARRAY(SELECT DISTINCT v FROM unnest(s) u(v) ORDER BY v) FROM t",
        "SELECT id, ARRAY(SELECT v::BIGINT * 2 + t.x FROM unnest(a) WITH ORDINALITY u(v, o) ORDER BY o DESC) FROM t",
        "SELECT id, ARRAY(SELECT v FROM unnest(a) WITH ORDINALITY u(v, o) ORDER BY o LIMIT 2) FROM t WHERE id < 300",
        "SELECT id FROM t WHERE x = ANY(ARRAY(SELECT v FROM unnest(a) u(v)))",
        "SELECT id FROM t WHERE len(ARRAY(SELECT 1 FROM t o WHERE o.x = t.x)) > 100",
        "SELECT ARRAY(SELECT ARRAY(SELECT o.id FROM t o WHERE o.x = k AND o.id < 60 ORDER BY o.id) FROM (SELECT DISTINCT x AS k FROM t) ORDER BY k)",
        "SELECT x, ARRAY(SELECT v FROM (SELECT unnest(array_agg(id)) AS v) q ORDER BY v DESC) FROM t WHERE id < 100 GROUP BY x",
        // Here, queries got the address of others that were gone, which were then taken for the same.
        "WITH w AS (SELECT ARRAY(SELECT c FROM (SELECT 1 INTERSECT SELECT 1) t(c)) AS a, ARRAY(SELECT c FROM (SELECT 1 INTERSECT SELECT 1) t(c)) AS b, ARRAY(SELECT c FROM (SELECT 1 INTERSECT SELECT 1) t(c)) AS c) SELECT a, CASE WHEN EXISTS (SELECT o.x EXCEPT SELECT 2) THEN ARRAY(SELECT 1) END, CASE WHEN EXISTS (SELECT o.x EXCEPT SELECT 2) THEN ARRAY(SELECT 1) END, CASE WHEN EXISTS (SELECT o.x EXCEPT SELECT 2) THEN ARRAY(SELECT 1) END FROM w, (VALUES (1), (2)) o(x)",
        // Lists that go by the order of a subquery.
        "SELECT x, array_agg(id) FROM (SELECT x, id FROM t ORDER BY y DESC, id) GROUP BY x",
        "SELECT array_agg(id) FROM (SELECT * FROM t ORDER BY s, id) WHERE x > 1",
        "SELECT x, string_agg(id::VARCHAR, ','), count(*), array_agg(y) FILTER (WHERE id % 3 = 0) FROM (SELECT * FROM t ORDER BY id DESC) WHERE id < 500 GROUP BY x",
        "SELECT x, first(id), last(id), first(s) FROM (SELECT * FROM t ORDER BY y, id DESC) GROUP BY x",
        "SELECT x, array_agg(k) FROM (SELECT x, p AS k, count(*) FROM t GROUP BY x, p ORDER BY count(*) DESC, p) GROUP BY x",
        "SELECT x, array_agg(id) FROM (SELECT * FROM (SELECT x, id FROM t ORDER BY id DESC LIMIT 100) WHERE id % 2 = 0) GROUP BY x",
        "SELECT t.id, (SELECT array_agg(i) FROM (SELECT o.id AS i FROM t o WHERE o.x = t.x AND o.id < 80 ORDER BY o.id DESC) q) FROM t WHERE t.id < 50",
        "SELECT t.id, (SELECT string_agg(i::VARCHAR, ',') FROM (SELECT o.id AS i, o.y FROM t o WHERE o.x = t.x ORDER BY 2 DESC, i LIMIT 4) q) FROM t WHERE t.id < 50",
        "SELECT t.id, (SELECT to_json(list(q.i)) FROM (SELECT o.id AS i FROM t o WHERE o.x = t.x AND o.id < 60 ORDER BY o.y DESC NULLS FIRST, o.id + 0) q WHERE q.i % 2 = 0) FROM t WHERE t.id < 50",
        "SELECT t.id, q.l, q.f FROM t, LATERAL (SELECT array_agg(i) AS l, first(i) AS f FROM (SELECT o.id AS i FROM t o WHERE o.x = t.x AND o.id < 60 ORDER BY o.id DESC) s) q WHERE t.id < 50",
        "SELECT x, array_agg(c), max(COLUMNS(*)) FROM (SELECT x, count(*) AS c FROM t GROUP BY x, p ORDER BY sum(id)) GROUP BY x",
        "SELECT array_agg(x) AS l FROM (SELECT DISTINCT x FROM t ORDER BY x DESC)",
        "SELECT array_agg(k) FROM (SELECT x AS k, count(*) FROM t GROUP BY ALL ORDER BY k)",
        // Outer joins with a condition.
        "SELECT id, v FROM t LEFT JOIN unnest(a) AS u(v) ON v > t.x",
        "SELECT t.id, v, o FROM t LEFT JOIN LATERAL unnest(s) WITH ORDINALITY AS u(v, o) ON o % 2 = 0 AND v <> 'a'",
        "SELECT t.id, v, w FROM t LEFT JOIN unnest(t.a) AS u(v) ON v = 2 LEFT JOIN unnest(t.b) AS u2(w) ON w IS NOT NULL AND v IS NULL",
        "SELECT count(*), count(v), sum(o.x) FROM t LEFT JOIN unnest(t.a) AS u(v) ON v > 0 JOIN t o ON o.id = t.x",
    ].map(Into::into).into();
    // Whether a list is null, in rows that are sorted.
    for list in ["a", "s", "n", "CASE WHEN x > 1 THEN a END"] {
        queries.extend([
            format!("SELECT id, coalesce({list}, []) FROM t ORDER BY y, id"),
            format!("SELECT id, ({list}) IS NULL FROM t ORDER BY y, id LIMIT 50"),
            format!("SELECT id, coalesce({list}, []), row_number() OVER (ORDER BY id DESC) FROM t"),
            format!("SELECT DISTINCT ON (x) x, id, coalesce({list}, []) FROM t ORDER BY x, id"),
        ]);
    }
    let expected = expected(&data.setup(&directory), &queries);
    for (kind, mut engine) in grouping_engines() {
        engine.add("t", data.table());
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("{query}, with {kind}"), engine.query(query), expected);
        }
    }
}

/// Without an order, values come in the one of the table.
#[test]
fn lists_in_the_order_of_the_table() {
    let mut random = Random(5);
    let directory = Directory::new("lists-in-order");
    let data = Data::new(5000, &mut random);
    let mut pairs = vec![];
    for column in ["id", "x", "y", "a", "s"] {
        for (key, condition) in [("1", "true"), ("x", "id % 3 < 2"), ("id // 3", "true"), ("y", "x IS NOT NULL")] {
            pairs.push((format!("SELECT {key} AS k, array_agg({column}) FROM t WHERE {condition} GROUP BY k"), format!("SELECT {key} AS k, array_agg({column} ORDER BY id) FROM t WHERE {condition} GROUP BY k")));
        }
    }
    let (ours, theirs): (Vec<String>, Vec<String>) = pairs.into_iter().unzip();
    let expected = expected(&data.setup(&directory), &theirs);
    for (kind, mut engine) in grouping_engines() {
        engine.add("t", data.table());
        for (query, expected) in ours.iter().zip(&expected) {
            check(&format!("{query}, with {kind}"), engine.query(query), expected);
        }
    }
}

/// Different values can have any order in a list if the query doesn't say one. So they're sorted here, which still shows each one that's missing or there twice.
#[test]
fn different_values_in_any_order() {
    let mut random = Random(8);
    let directory = Directory::new("different-values");
    let data = Data::new(4000, &mut random);
    let sorted = |list: &str| format!("(SELECT array_agg(v ORDER BY v) FROM unnest(g.{list}) u(v))");
    let mut queries = vec![];
    for column in ["id", "x", "p", "y", "a", "s", "n", "d[1]", "x > 1", "CASE id % 5 WHEN 0 THEN 'nan'::DOUBLE ELSE x END", "DATE '2020-01-01' + x", "'a longer text for number ' || id % 100", "5", "NULL::INTEGER"] {
        let of = format!("array_agg(DISTINCT {column})");
        queries.extend([
            format!("SELECT {} FROM (SELECT {of} AS l FROM t) g", sorted("l")),
            format!("SELECT {} FROM (SELECT {of} AS l FROM t WHERE id < 0) g", sorted("l")),
            format!("SELECT k, {} FROM (SELECT x AS k, {of} AS l FROM t GROUP BY x) g", sorted("l")),
            format!("SELECT k, {}, c FROM (SELECT y AS k, {of} FILTER (WHERE p > 1) AS l, count(*) AS c FROM t GROUP BY y) g", sorted("l")),
            // Next to others, also ones that need the order of the table or sort their values.
            format!("SELECT k, {}, {}, c, i, e FROM (SELECT id % 700 AS k, {of} AS l, array_agg(DISTINCT p) AS m, count(DISTINCT {column}) AS c, array_agg(id) AS i, median(p) AS e FROM t GROUP BY k) g", sorted("l"), sorted("m")),
            format!("SELECT k, {}, {}, i, c FROM (SELECT x AS k, {of} AS l, {of} FILTER (WHERE id % 3 = 1) AS m, array_agg(DISTINCT {column} ORDER BY {column} DESC) AS i, sum(DISTINCT p) AS c FROM t GROUP BY x HAVING count(*) > 2) g", sorted("l"), sorted("m")),
            format!("SELECT k, q, {}, c, s FROM (SELECT x AS k, p AS q, {of} AS l, count(*) AS c, sum(DISTINCT id % 10) AS s FROM t GROUP BY CUBE (x, p)) g", sorted("l")),
        ]);
    }
    let expected = expected(&data.setup(&directory), &queries);
    for (kind, mut engine) in grouping_engines() {
        engine.add("t", data.table());
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("{query}, with {kind}"), engine.query(query), expected);
        }
    }
}

/// A random query with such lists, next to each other and to other aggregates.
fn query_with_different_values(random: &mut Random) -> String {
    let values = [
        "id", "id % 100", "x", "p", "y", "a", "s", "n", "m", "d[1]", "x > 1", "p * 1.5::DOUBLE", "DATE '2020-01-01' + x", "'number ' || id % 1000 || ' has more than 12 bytes'", "NULLIF(x, 2)", "7",
    ];
    let mut keys: Vec<&str> = (0..random.below(3)).map(|_| *random.pick(&["x", "p", "y", "id % 3", "id % 1000", "id // 2", "a", "x > 1"])).collect();
    keys.dedup();
    let first = *random.pick(&values);
    let lists: Vec<String> = (0..1 + random.below(3)).map(|_| {
        // Several aggregates of the same values share a part of the work.
        let value = if random.below(3) == 0 { first } else { *random.pick(&values) };
        let filter = random.pick(&["", "", "", "id % 3 = 1", "p > 1", "x IS NOT NULL", "id < 0", "y <> 'a'"]);
        format!("array_agg(DISTINCT {value}){}", if filter.is_empty() { String::new() } else { format!(" FILTER (WHERE {filter})") })
    }).collect();
    let others: Vec<String> = (0..random.below(3)).map(|_| {
        let of_first = [format!("count(DISTINCT {first})"), format!("array_agg(DISTINCT {first} ORDER BY {first})")];
        let others = ["count(*)", "sum(DISTINCT x)", "max(y)", "median(p)", "string_agg(DISTINCT y, ',' ORDER BY y)", "array_agg(id ORDER BY id)"].map(String::from);
        random.pick(&[&of_first[..], &others[..]].concat()).clone()
    }).collect();
    let filter = random.pick(&["", "", "", " WHERE id % 7 = 3", " WHERE x > 100", " WHERE id < 2000"]);
    let all = keys.join(", ");
    let mut group = match random.below(5) {
        _ if keys.is_empty() => String::new(),
        0 => format!(" GROUP BY ROLLUP ({all})"),
        1 => format!(" GROUP BY CUBE ({all})"),
        2 => format!(" GROUP BY GROUPING SETS (({all}), ())"),
        _ => format!(" GROUP BY {all}"),
    };
    if !keys.is_empty() && random.below(4) == 0 {
        group += &format!(" HAVING {}", random.pick(&["count(*) > 2".to_string(), format!("array_length({}) > 1", lists[0])]));
    }
    let mut outputs: Vec<String> = (0..keys.len()).map(|number| format!("k{number}")).collect();
    outputs.extend((0..lists.len()).map(|number| if random.below(4) == 0 { format!("array_length(l{number})") } else { format!("(SELECT array_agg(v ORDER BY v) FROM unnest(g.l{number}) u(v))") }));
    outputs.extend((0..others.len()).map(|number| format!("o{number}")));
    let named = |of: &[String], letter: &str| of.iter().enumerate().map(|(number, expr)| format!("{expr} AS {letter}{number}")).collect::<Vec<_>>();
    let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
    let inner = [named(&keys, "k"), named(&lists, "l"), named(&others, "o")].concat();
    format!("SELECT {} FROM (SELECT {} FROM t{filter}{group}) g", outputs.join(", "), inner.join(", "))
}

/// `DISTINCT_SEED` and `DISTINCT_TABLES` choose the first table and how many there are.
#[test]
fn random_different_values() {
    for seed in random::seeds("DISTINCT_SEED", "DISTINCT_TABLES", 4) {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("random-different-values-{seed}"));
        // A list can have a value from each row. The subqueries that sort them take memory for the square of how many that are, because the whole list is their key.
        let data = Data::new(*random.pick(&[1, 30, 300, 1000, 1000]), &mut random);
        let queries: Vec<String> = (0..30).map(|_| query_with_different_values(&mut random)).collect();
        let expected = expected(&data.setup(&directory), &queries);
        let mut engines = grouping_engines();
        engines.iter_mut().for_each(|(_, engine)| engine.add("t", data.table()));
        for (query, expected) in queries.iter().zip(&expected) {
            for _ in 0..3 {
                let (kind, engine) = random.pick(&engines);
                check(&format!("{query}, with {kind}. To repeat this: {}DISTINCT_SEED={seed} DISTINCT_TABLES=1", random::repeat()), engine.query(query), expected);
            }
        }
    }
}

/// Casts, lists as text, and lists that are put together. The first query of each pair is ours, and the second one says the same in DuckDB.
#[test]
fn lists_in_other_forms() {
    let mut random = Random(11);
    let directory = Directory::new("other-lists");
    let data = Data::new(4000, &mut random);
    let same = |list: &[&str]| list.iter().map(|value| (value.to_string(), value.to_string())).collect::<Vec<_>>();
    let mut values = same(&[
        "a::BIGINT[]", "a::DOUBLE[]", "a::VARCHAR[]", "a::DECIMAL(18, 2)[]", "d::VARCHAR[]", "n::BIGINT[][]", "n::VARCHAR[][]", "n::VARCHAR[]", "long::VARCHAR[]", "TRY_CAST(s AS INTEGER[])",
        "a::VARCHAR", "b::VARCHAR", "d::VARCHAR", "s::VARCHAR", "n::VARCHAR", "m::VARCHAR", "long::VARCHAR", "length(s::VARCHAR)", "'list: ' || a::VARCHAR",
        "a = b", "a < b", "b >= a", "a = a2::BIGINT[]", "array_position(a, p)", "array_contains(a, p)", "a::BIGINT[] = b", "(a::VARCHAR[])[1]", "len(a::VARCHAR[])",
        "a::VARCHAR[] = s", "greatest(a::BIGINT[], b)", "CASE WHEN x > 1 THEN a ELSE b END",
        // For negative numbers, that's -0.
        "ARRAY[d[1] * 0.0::DOUBLE] = ARRAY[0.0::DOUBLE]", "ARRAY[d[1] * 0.0::DOUBLE, 1.5::DOUBLE] < ARRAY[0.0::DOUBLE, 1.0::DOUBLE]",
        "TRY_CAST(ARRAY['-0', p::VARCHAR] AS DOUBLE[]) = TRY_CAST(ARRAY['0', p::VARCHAR] AS DOUBLE[])",
    ]);
    // Whether something is in a list that's null is null, and not false.
    values.extend([("p", "a"), ("x", "b"), ("1.5", "d"), ("y", "a::VARCHAR[]")].map(|(value, list)| (format!("{value} = ANY({list})"), format!("CASE WHEN {list} IS NOT NULL THEN {value} = ANY({list}) END"))));
    let or_empty = |list: &str, of: &str| format!("coalesce({list}, []::{of}[])");
    for (left, right, of) in [("a", "a2", "INT"), ("a", "b", "BIGINT"), ("s", "s2", "VARCHAR"), ("n", "n", "INT[]"), ("long", "a", "INT"), ("a::VARCHAR[]", "s", "VARCHAR")] {
        let both = format!("CASE WHEN {left} IS NOT NULL OR {right} IS NOT NULL THEN list_concat({}, {}) END", or_empty(left, of), or_empty(right, of));
        values.extend([(format!("{left} || {right}"), both.clone()), (format!("array_cat({left}, {right})"), both)]);
    }
    for (list, value, of) in [("a", "x", "INT"), ("a", "p", "BIGINT"), ("s", "y", "VARCHAR"), ("n", "a", "INT[]"), ("b", "7", "BIGINT")] {
        let list_of = or_empty(list, of);
        values.extend([
            (format!("{list} || {value}"), format!("list_concat({list_of}, [{value}])")), (format!("array_append({list}, {value})"), format!("list_concat({list_of}, [{value}])")),
            (format!("{value} || {list}"), format!("list_concat([{value}], {list_of})")), (format!("array_prepend({value}, {list})"), format!("list_concat([{value}], {list_of})")),
        ]);
    }
    for list in ["a", "b", "d", "s", "long"] {
        let joined = |list: &str, separator: &str| format!("CASE WHEN {list} IS NOT NULL THEN coalesce(array_to_string({list}, '{separator}'), '') END");
        values.push((format!("array_to_string({list}, ', ')"), joined(list, ", ")));
        values.push((format!("array_to_string({list}, '', 'none')"), joined(&format!("list_transform({list}::VARCHAR[], lambda v: coalesce(v, 'none'))"), "")));
    }
    for (separator, null) in [("' '", None), ("'a'", None), ("','", Some("Null")), ("'er t'", Some("")), ("NULL", None), ("''", None)] {
        let split = match separator {
            "''" => "[y]".into(),
            _ => format!("CASE WHEN y = '' THEN [] ELSE string_split(y, {}) END", separator.replace("NULL", "''")),
        };
        let split = format!("CASE WHEN y IS NOT NULL THEN {split} END").replace("THEN [y]", "THEN CASE WHEN y = '' THEN [] ELSE [y] END");
        values.push(match null {
            None => (format!("string_to_array(y, {separator})"), split),
            Some(null) => (format!("string_to_array(y, {separator}, '{null}')"), format!("list_transform({split}, lambda v: nullif(v, '{null}'))")),
        });
    }
    for (list, of) in [("a", "INTEGER[]"), ("b", "BIGINT[]"), ("n", "INTEGER[][]"), ("long", "INTEGER[]"), ("a", "VARCHAR[]"), ("n", "VARCHAR[][]")] {
        values.push((format!("replace({list}::VARCHAR, 'NULL', 'null')::JSON::{of}"), format!("{list}::{of}")));
    }
    values.push(("('{\"x\": ' || replace(a::VARCHAR, 'NULL', 'null') || '}')::JSON->'x'::INTEGER[]".into(), "a".into()));
    // Both have the same zero.
    let zero = |zero: &str| format!("TRY_CAST(string_to_array('{zero},' || coalesce(y, ''), ',') AS DOUBLE[])");
    values.push((format!("{} = {}", zero("-0"), zero("0")), "true".into()));
    // A value that nobody needs never fails.
    values.push(("CASE WHEN len(s) = 0 THEN s::INTEGER[] END".into(), "CASE WHEN len(s) = 0 THEN []::INTEGER[] END".into()));
    values.push(("CASE WHEN y = 'a' THEN ('[\"' || y || '\"]')::JSON::VARCHAR[] WHEN y = 'b' THEN [y] ELSE NULL END".into(), "CASE WHEN y IN ('a', 'b') THEN [y] END".into()));
    let mut pairs = vec![];
    for (number, (ours, theirs)) in values.iter().enumerate() {
        let query = |value: &str| match number % 4 {
            0 => format!("SELECT id, {value} FROM t"),
            1 => format!("SELECT id, {value} FROM t WHERE id % 13 = 5 AND x > 0"),
            2 => format!("SELECT {value} AS k, count(*) FROM t GROUP BY k"),
            _ => format!("SELECT t.id, {value} FROM t LEFT JOIN (SELECT id AS i FROM t WHERE x > 1) o ON t.id = o.i WHERE {value} IS NOT NULL"),
        };
        pairs.push((format!("SELECT id, {ours} FROM t"), format!("SELECT id, {theirs} FROM t")));
        pairs.push((query(ours), query(theirs)));
    }
    let (ours, theirs): (Vec<String>, Vec<String>) = pairs.into_iter().unzip();
    let expected = expected(&data.setup(&directory), &theirs);
    for mut engine in filtering_engines() {
        engine.add("t", data.table());
        for (query, expected) in ours.iter().zip(&expected) {
            check(query, engine.query(query), expected);
        }
    }
}

fn single(engine: &Engine, sql: &str) -> String {
    match engine.query(&format!("SELECT {sql}")) {
        Ok(result) => {
            let row = result.rows.iter().next().unwrap();
            row.map(|value| value.map_or("NULL".into(), |value: Value| value.to_string())).collect::<Vec<_>>().join("; ")
        }
        Err(error) => format!("error: {error}"),
    }
}

/// What we do in another way than others, and what isn't possible.
#[test]
fn single_lists() {
    let engine = engine();
    let mut wrong = String::new();
    for (sql, expected) in [
        ("ARRAY[1, 2.5, NULL]", "[1.0, 2.5, NULL]"),
        ("[[1, 2], [], NULL]", "[[1, 2], [], NULL]"),
        ("[[], ['a']]", "[[], [a]]"),
        ("ARRAY['a', 'b c', 'd,e', '', 'null', NULL]", "[a, b c, 'd,e', '', 'null', NULL]"),
        // There's only one zero in a list, unlike in DuckDB.
        ("ARRAY[-0.0::DOUBLE, 0.0::DOUBLE], ARRAY[-0.0::DOUBLE] = ARRAY[0.0::DOUBLE]", "[0.0, 0.0]; true"),
        // As in PostgreSQL. In DuckDB, it's 0.
        ("array_length(ARRAY[]::INTEGER[], 1), array_length(ARRAY[]::INTEGER[]), array_length([1, 2], 1)", "0; 0; 2"),
        ("array_length(NULL::INTEGER[], 1), array_length(NULL::INTEGER[])", "NULL; NULL"),
        // There's nothing in another dimension, as in PostgreSQL and DataFusion.
        ("array_length([1, 2], 2), array_length([1, 2], 0)", "NULL; NULL"),
        ("array_length([[1, 2]], 2)", "error: not supported: `array_length([[1, 2]], 2)`, because lists only have one dimension"),
        // The same goes for a list that's null. In DuckDB, these are false and true.
        ("1 = ANY(NULL::INTEGER[]), 1 <> ALL(NULL::INTEGER[])", "NULL; NULL"),
        // From the end, as in DuckDB. In PostgreSQL, there's never anything before the first value.
        ("ARRAY[1, 2, 3][-1], ARRAY[1, 2, 3][-3], ARRAY[1, 2, 3][-4], ARRAY[1, 2, 3][0], ARRAY[1, 2, 3][NULL]", "3; 1; NULL; NULL; NULL"),
        ("ARRAY[1, 2, 3][2:], ARRAY[1, 2, 3][:-2], ARRAY[1, 2, 3][-9:9], ARRAY[1, 2, 3][3:2]", "[2, 3]; [1, 2]; [1, 2, 3]; []"),
        ("[[1, 2], [3]][1][2], [['a']][1]", "2; [a]"),
        // Numbers of other types are the same if their values are.
        ("1.0 = ANY([1, 2]), 1.5 = ANY([1, 2]), 1.5 = ANY([1, NULL]), 1.5 <> ALL([1, 2]), 2 = ANY([1.0, 2.0])", "true; false; NULL; true; true"),
        ("'2020-01-02' = ANY([DATE '2020-01-02']), [1, 2] = [1.0, 2.0], [1, 2] < [1.5::DOUBLE]", "true; true; true"),
        ("[1, NULL]::VARCHAR[], ['1', '2']::BIGINT[], [NULL]::DATE[], [[], [1]]::VARCHAR[][]", "[1, NULL]; [1, 2]; [NULL]; [[], [1]]"),
        ("['x']::INTEGER[]", "error: cannot convert 'x' to INTEGER. `TRY_CAST` would give null instead"),
        // Nothing that's for text works for lists.
        ("upper([1])", "error: not supported: upper([1])"),
        ("['a'] LIKE 'a'", "error: not supported: ['a'] LIKE 'a'"),
        ("['a'] = 'a'", "error: not supported: comparing `['a']` with `'a'`"),
        ("[1] = 1", "error: not supported: comparing INTEGER[] with INTEGER"),
        ("[1] + 1", "error: not supported: calculating with INTEGER[] and INTEGER"),
        ("sum([1])", "error: not supported: `sum([1])`, because it's of INTEGER[]"),
        ("median([1])", "error: not supported: `median([1])`, because it's of INTEGER[]"),
        ("('{\"x\": 1}'::JSON)['x'], 5[1]", "error: not supported: `5[1]`, because `5` is INTEGER, and neither a list, a struct nor JSON"),
        ("[1]['x']", "error: not supported: `[1]['x']`, because a place in a list has to be a whole number"),
        ("['{\"x\": [1, 7]}'::JSON][1]['x'][1]", "7"),
        // Arrays in JSON.
        ("'[1, null, \"3\"]'::JSON::INTEGER[], '[\"a b\", null, 1, {\"x\": [2]}]'::JSON::TEXT[], 'null'::JSON::TEXT[]", "[1, NULL, 3]; [a b, NULL, 1, '{\"x\": [2]}']; NULL"),
        ("'[1, null, {\"a\": \"b\"}]'::JSON::JSON[], '[[1], [], null]'::JSON::BIGINT[][]", "[1, null, {\"a\": \"b\"}]; [[1], [], NULL]"),
        ("'[1, \"x\"]'::JSON::INTEGER[]", "error: cannot convert '\"x\"' to INTEGER. `TRY_CAST` would give null instead"),
        ("'{\"a\": 1}'::JSON::INTEGER[]", "error: cannot convert '{\"a\": 1}' to JSON[]. `TRY_CAST` would give null instead"),
        ("TRY_CAST('[1, \"x\"]'::JSON AS INTEGER[]), TRY_CAST('5'::JSON AS INTEGER[])", "[1, NULL]; NULL"),
        // A list that's null is like an empty one, and the same goes for a null without a type. As in PostgreSQL.
        ("[1] || NULL, NULL::INTEGER[] || [1], NULL::INTEGER[] || NULL::INTEGER[], array_append(NULL::INTEGER[], 1), [1] || NULL::INTEGER", "[1]; [1]; NULL; [1]; [1, NULL]"),
        ("[1, 2] || 2.5, 'a' || ['b'], [[1]] || [2], [3] || [[1]], [] || [1]", "[1.0, 2.0, 2.5]; [a, b]; [[1], [2]]; [[3], [1]]; [1]"),
        ("[1] || 'a'", "error: not supported: choosing between INTEGER and VARCHAR"),
        ("array_to_string([1, NULL, 3], ','), array_to_string([1, NULL, 3], ',', '*'), array_to_string([]::TEXT[], ','), array_to_string(NULL::TEXT[], ',')", "1,3; 1,*,3; ; NULL"),
        ("string_to_array('a,b,,c', ',', ''), string_to_array('', ','), string_to_array('abc', NULL), string_to_array('a,b', '')", "[a, b, NULL, c]; []; [a, b, c]; ['a,b']"),
        ("['a b', 'c,d', NULL]::TEXT || '!', [[1, 2], NULL]::TEXT, [TIMESTAMP '2020-01-02 03:04:05']::TEXT, [DATE '2020-01-02', NULL]::TEXT", "[a b, 'c,d', NULL]!; [[1, 2], NULL]; ['2020-01-02 03:04:05']; [2020-01-02, NULL]"),
    ] {
        let found = single(&engine, sql);
        if found != expected {
            writeln!(wrong, "{sql}\n    is {found}\n    not {expected}").unwrap();
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// Null in a list is a value like any other, so whatever fails in one can't count as a list that's null.
#[test]
fn keys_that_fail() {
    let mut engine = make_engine(Options::default());
    let table = |values: &[Option<i64>], texts: &[Option<&str>]| {
        let large = values.iter().map(|value| value.map(|value| if value == i32::MAX as i64 { i64::MAX } else { value })).collect::<Vec<_>>();
        MemoryTable::new(vec![("x".into(), MemoryColumn::nullable(Type::Int32, values)), ("y".into(), MemoryColumn::nullable(Type::Int64, &large)), ("s".into(), MemoryColumn::text(texts))])
    };
    engine.add("t", table(&[Some(1), Some(i32::MAX as i64)], &[Some("2"), Some("two")]));
    engine.add("u", table(&[Some(2), None], &[None, None]));
    for (condition, fails) in [
        ("ARRAY[t.x + 1] = ARRAY[u.x]", true), ("ARRAY[t.x + 1, 5] = ARRAY[u.x, 5]", true), ("ARRAY[t.x] = ARRAY[u.x - 1]", false), ("ARRAY[t.y + 1] = ARRAY[u.y]", true),
        ("ARRAY[t.s::INTEGER] = ARRAY[u.x]", true), ("ARRAY[TRY_CAST(t.s AS INTEGER), 1] = ARRAY[u.x, u.x - 1]", false),
    ] {
        let result = engine.query(&format!("SELECT count(*) FROM t JOIN u ON {condition}"));
        match result {
            Ok(result) => assert!(!fails && cells(&result) == [[Some(Cell::Number(1))]], "{condition}: {:?}", cells(&result)),
            Err(runtime::Error::Compiler(error)) => assert!(fails && error.is_about_row(), "{condition}: {error}"),
            Err(error) => panic!("{condition}: {error}"),
        }
    }
}

/// Lists in stored results count towards the memory of a query, for as long as these are there.
#[test]
fn memory_of_lists() {
    const ROWS: i64 = 100_000;
    let fits = |megabytes: usize, sql: &str| {
        let mut engine = make_engine(Options { threads: 2, query_memory: megabytes << 20, ..Default::default() });
        engine.add("numbers", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&(0..ROWS).collect::<Vec<_>>()))]));
        match engine.query(sql) {
            Ok(result) => {
                assert_eq!(cells(&result), [[Some(Cell::Number(ROWS as i128)), Some(Cell::Number(ROWS as i128 + 38))]], "{sql}");
                true
            }
            Err(runtime::Error::QueryMemory(_)) => false,
            Err(error) => panic!("{sql}: {error}"),
        }
    };
    // Each of these takes 16 MB for its lists, and 2 MB for everything else. The join needs both of them at the same time.
    let lists = |start: usize| format!("SELECT n, row_number() OVER (ORDER BY n) AS place, ARRAY[{}] AS l FROM numbers", (start..start + 20).map(|more| format!("n + {more}")).collect::<Vec<_>>().join(", "));
    let one = format!("WITH a AS ({}) SELECT count(*), max(a.l[20]) + 20 FROM a JOIN numbers ON a.place = numbers.n + 1", lists(0));
    let two = format!("WITH a AS ({}), b AS ({}) SELECT count(*), max(b.l[20]) FROM a JOIN b ON a.place = b.place WHERE a.l < b.l", lists(0), lists(20));
    assert!(fits(60, &one));
    assert!(fits(150, &two));
    // If the lists didn't count, 60 MB would be enough.
    assert!(!fits(75, &two));
}
