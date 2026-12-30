//! What DuckDB returned for queries over files that don't change. It takes most of the time of such tests, and always returns the same.
//!
//! The results are in the system's folder for temporary files, so that all copies of the repository share them. Each one is stored with everything that it depends
//! on: DuckDB's version, the files, and the query. If any of that changes, DuckDB runs the query again. To run all of them again, delete the [`folder`].

use super::common::{Directory, Row, duckdb, outputs, rows_of};
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
};

static VERSION: LazyLock<String> = LazyLock::new(|| String::from_utf8(Command::new("duckdb").args(["-no-agent", "--version"]).output().unwrap().stdout).unwrap());

fn folder() -> PathBuf {
    let folder = std::env::temp_dir().join("asmsql-duckdb-results");
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn number_of(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Another process can do the same at any time. So everything gets a name of its own first, and nobody sees half of it.
fn own_name(path: &Path) -> PathBuf {
    path.with_extension(format!("{}.new", std::process::id()))
}

/// Like [`results`](super::common::results), for a script that only makes views over these files. Errors aren't stored, because they can have other reasons.
pub fn stored_results(setup: &str, files: &[PathBuf], queries: &[String]) -> Vec<Result<Vec<Row>, String>> {
    let state = |file: &PathBuf| {
        let metadata = fs::metadata(file).unwrap();
        format!("{} {} {:?}\n", file.display(), metadata.len(), metadata.modified().unwrap())
    };
    let depends_on = format!("{}{}{setup}", *VERSION, files.iter().map(state).collect::<String>());
    let keys: Vec<String> = queries.iter().map(|query| format!("{depends_on}{query}\n---- Result ----\n")).collect();
    let paths: Vec<PathBuf> = keys.iter().map(|key| folder().join(format!("{:016x}.csv", number_of(key)))).collect();
    let stored = |(key, path): (&String, &PathBuf)| fs::read_to_string(path).ok()?.strip_prefix(key.as_str()).map(str::to_string);
    let mut results: Vec<Option<Result<String, String>>> = keys.iter().zip(&paths).map(|place| stored(place).map(Ok)).collect();

    let missing: Vec<usize> = (0..queries.len()).filter(|&number| results[number].is_none()).collect();
    if !missing.is_empty() {
        let asked: Vec<String> = missing.iter().map(|&number| queries[number].clone()).collect();
        for (&number, output) in missing.iter().zip(outputs(setup, &asked)) {
            if let Ok(output) = &output {
                let new = own_name(&paths[number]);
                fs::write(&new, format!("{}{output}", keys[number])).unwrap();
                fs::rename(new, &paths[number]).unwrap();
            }
            results[number] = Some(output);
        }
    }
    results.into_iter().map(|output| output.unwrap().map(|output| rows_of(&output))).collect()
}

/// A folder with the files that DuckDB makes with a script, which gets the path of the folder. They stay there for the next time.
pub fn stored_files(name: &str, script: impl Fn(&Path) -> String) -> PathBuf {
    let path = folder().join(format!("{name}-{:016x}", number_of(&format!("{}{}", *VERSION, script(Path::new(""))))));
    if !path.exists() {
        let new = Directory(own_name(&path));
        fs::create_dir_all(&new.0).unwrap();
        duckdb(&script(&new.0));
        // If somebody else was faster, theirs are the same.
        let _ = fs::rename(&new.0, &path);
    }
    path
}
