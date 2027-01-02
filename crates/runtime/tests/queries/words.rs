//! The lists of words for the tab key. Nothing else uses them, so nobody would notice if they don't fit what the engine knows.

use crate::scripts::engine;
use runtime::{Cancel, Session, typing::FUNCTIONS};
use std::{collections::BTreeSet, fs, path::Path};

/// These work in the same places, but aren't functions, or nobody should have to write them.
const NO_FUNCTIONS: [&str; 11] = ["all", "comprehension", "current_date", "current_time", "current_timestamp", "distinct", "list_comprehension", "localtime", "localtimestamp", "not", "row"];

/// Each function takes one of these.
const ARGUMENTS: &[&str] = &[
    "", "i", "i, i", "f", "s", "b", "day", "t", "z", "v", "l", "ls", "st", "m", "j", "bytes", "id", "f, f", "b, b", "s, s", "s, i", "i, s", "bytes, i", "day, day", "t, t", "day, i", "l, i", "ls, s", "l, l", "ls, ls", "m, 'a'", "m, m", "j, '$.a'", "j, j", "j, '{a}'",
    "'day', t", "'day', day, day", "'day', i, day", "INTERVAL '1 day', t", "t, '%Y'", "s, '%Y'", "s, 'YYYY'", "s, 'a', 'b'", "s, i, i", "s, i, s", "s, 'x', i", "i, i, i", "f, 0.5", "f, f, f, 5", "s, 'a', i, 'b'", "l, x -> x + 1", "l, x -> x > 1", "l, (x, y) -> x + y", "l, i, i",
    "st, a := 1", "a := 1", "'a', i", "j, '$.a', 1", "'UTC', t", "i, 2, 3, 4, 5, 6", "s, 'sha256'", "ls, 'x'", "'x', ls", "ls, [1]", "'5 a'", "s, 1, 2, 'x'", "l, 0.5", "'%d', i", "b, i, i", "'a' IN s", "YEAR FROM t", "l, 'sum'",
];
/// What can come after the brackets.
const ENDS: &[&str] = &["", " OVER (ORDER BY i)", " WITHIN GROUP (ORDER BY f)"];

const COLUMNS: &str = "1 AS i, 1.5::DOUBLE AS f, 'a' AS s, true AS b, DATE '2024-01-01' AS day, TIMESTAMP '2024-01-01' AS t, TIMESTAMPTZ '2024-01-01' AS z, INTERVAL '1 day' AS v, [1, 2] AS l, ['a'] AS ls, {'a': 1} AS st, MAP {'a': 1} AS m, '{}'::JSON AS j, 'a'::BLOB AS bytes, 'a0eebc999c0b4ef8bb6d6bb9bd380a11'::UUID AS id";

fn is_known(session: &mut Session, function: &str) -> bool {
    let calls = ENDS.iter().flat_map(|end| ARGUMENTS.iter().take(if end.is_empty() { usize::MAX } else { 3 }).map(move |arguments| format!("DESCRIBE SELECT {function}({arguments}){end} FROM x")));
    calls.into_iter().any(|sql| session.run(&sql, &Cancel::new(), |_| {}).is_ok())
}

/// All words in quotes in the sources of the front end.
fn words_in(folder: &Path, words: &mut BTreeSet<String>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            words_in(&path, words);
        } else {
            let source = fs::read_to_string(path).unwrap();
            words.extend(source.split('"').filter(|word| word.len() > 1 && word.starts_with(|c: char| c.is_ascii_lowercase()) && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')).map(String::from));
        }
    }
}

#[test]
fn functions_for_the_tab_key() {
    let engine = engine();
    let mut session = engine.session();
    session.run(&format!("CREATE VIEW x AS SELECT {COLUMNS}"), &Cancel::new(), |_| {}).unwrap();
    let mut words = BTreeSet::new();
    words_in(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../compiler/src/front_end"), &mut words);
    let is_new = |word: &&String| !FUNCTIONS.contains(&&word[..]) && !NO_FUNCTIONS.contains(&&word[..]);
    let missing: Vec<&String> = words.iter().filter(is_new).filter(|word| is_known(&mut session, word)).collect();
    let unknown: Vec<&&str> = FUNCTIONS.iter().filter(|name| !is_known(&mut session, name)).collect();
    assert!(missing.is_empty() && unknown.is_empty() && FUNCTIONS.is_sorted(), "missing: {missing:?}, unknown: {unknown:?}");
}
