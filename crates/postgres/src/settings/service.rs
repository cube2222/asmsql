//! `~/.pg_service.conf`, which has some settings for each name:
//!
//! ```text
//! [shop]
//! host=db.example.com
//! user=anna
//! ```

use super::{Origin, wrong};
use crate::{Environment, Result};
use std::{fs, path::{Path, PathBuf}};

/// The name and the value of each setting, and the number of its line.
type Found = Vec<(String, Vec<u8>, usize)>;

/// The settings of a service from the first file that has it: the user's, and then those for all users of the machine.
pub fn read(name: &str, given: Option<PathBuf>, environment: &Environment) -> Result<(Found, Origin)> {
    let own = given.or_else(|| Some(environment.home.as_ref()?.join(".pg_service.conf")));
    let shared = environment.variable("PGSYSCONFDIR").map_or(environment.shared.clone(), |folder| vec![folder.into()]);
    let files: Vec<PathBuf> = own.into_iter().chain(shared.into_iter().map(|folder| folder.join("pg_service.conf"))).collect();
    for file in &files {
        let Ok(content) = fs::read(file) else { continue };
        if let Some(settings) = find(name, &content, file)? {
            return Ok((settings, Origin::Service { name: name.into(), file: file.clone() }));
        }
    }
    let files: Vec<String> = files.iter().map(|file| format!("`{}`", file.display())).collect();
    wrong(format!("there's no service `{name}`. It could be in {}", files.join(", ")))
}

fn find(name: &str, content: &[u8], file: &Path) -> Result<Option<Found>> {
    let mut found: Option<Found> = None;
    for (number, line) in content.split(|byte| *byte == b'\n').enumerate() {
        let line = line.trim_ascii();
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        if let Some(section) = line.strip_prefix(b"[") {
            if found.is_some() {
                break;
            }
            found = (section.strip_suffix(b"]") == Some(name.as_bytes())).then(Vec::new);
            continue;
        }
        let Some(settings) = &mut found else { continue };
        if line.starts_with(b"ldap") {
            return wrong(format!("the service `{name}` in `{}` is on a server with LDAP, which isn't supported", file.display()));
        }
        // The line could have a password, so it isn't shown.
        let Some(at) = line.iter().position(|byte| *byte == b'=') else { return wrong(format!("line {} of `{}` has no `=`", number + 1, file.display())) };
        let keyword = String::from_utf8_lossy(line[..at].trim_ascii()).into_owned();
        settings.push((keyword, line[at + 1..].trim_ascii().to_vec(), number + 1));
    }
    Ok(found)
}
