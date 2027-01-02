//! What somebody has typed in earlier sessions: `~/.local/state/asmsql/history`, with a statement in each line. Several sessions can write to it at the same time.

use crate::{folder_of, has_password};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

pub struct History {
    /// `None` if it can't be written.
    file: Option<File>,
}

impl History {
    /// As many statements are still there in the next session.
    pub const MOST: usize = 10_000;

    /// Also returns what's in there so far.
    pub fn open() -> (History, Vec<String>) {
        let folder = folder_of("XDG_STATE_HOME", ".local/state");
        let path = folder.join("history");
        match read(&folder, &path) {
            Ok((file, statements)) => (History { file: Some(file) }, statements),
            Err(error) => {
                eprintln!("warning: {}: {error}. So the next session won't know what was typed in this one", path.display());
                (History { file: None }, vec![])
            }
        }
    }

    /// Passwords are only there until the end of the session.
    pub fn add(&mut self, statement: &str) {
        if let Some(file) = &mut self.file && !has_password(statement) {
            // At once, so that nothing of other sessions gets in between. If the disk is full, that's no reason to stop.
            _ = file.write_all(as_line(statement).as_bytes());
        }
    }
}

fn read(folder: &Path, path: &Path) -> io::Result<(File, Vec<String>)> {
    DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    let open = |path: &Path| OpenOptions::new().append(true).create(true).mode(0o600).open(path);
    let mut file = open(path)?;
    let mut statements: Vec<String> = String::from_utf8_lossy(&fs::read(path)?).lines().map(of_line).collect();
    // Not each time, because all of it has to be written again.
    if statements.len() > 2 * History::MOST {
        statements.drain(..statements.len() - History::MOST);
        let shorter = folder.join(format!("history.{}", std::process::id()));
        file = open(&shorter)?;
        file.write_all(statements.iter().map(|statement| as_line(statement)).collect::<String>().as_bytes())?;
        fs::rename(shorter, path)?;
    }
    Ok((file, statements))
}

fn as_line(statement: &str) -> String {
    statement.replace('\\', "\\\\").replace('\n', "\\n") + "\n"
}

fn of_line(line: &str) -> String {
    let mut parts = line.split("\\\\").map(|part| part.replace("\\n", "\n"));
    let first = parts.next().unwrap_or_default();
    parts.fold(first, |before, part| before + "\\" + &part)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_as_lines() {
        for statement in ["SELECT 1;", "SELECT\n  1;\n", "SELECT '\\n', '\\\\n\\', '\\\n';", "\\\\\\n\n\\"] {
            let line = as_line(statement);
            assert!(line.find('\n') == Some(line.len() - 1) && of_line(line.trim_end_matches('\n')) == statement, "{line}");
        }
    }
}
