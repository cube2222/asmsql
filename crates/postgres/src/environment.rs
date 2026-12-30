//! What the process knows about its user, apart from the URL.

use std::{collections::HashMap, ffi::{CStr, OsString}, path::PathBuf};

/// Where to look for settings that a URL doesn't have. Tests have one of their own.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    pub variables: HashMap<String, OsString>,
    /// Where `.pgpass`, `.pg_service.conf` and `.postgresql` are.
    pub home: Option<PathBuf>,
    /// What the user is called on this machine.
    pub user: Option<String>,
    /// Folders in which a server on the same machine could have its socket. It depends on who has built it.
    pub sockets: Vec<PathBuf>,
    /// Folders that could have a `pg_service.conf` for all users.
    pub shared: Vec<PathBuf>,
}

impl Environment {
    pub fn of_process() -> Environment {
        let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect();
        Environment {
            variables: std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value))).collect(),
            home: std::env::home_dir(),
            user: user_name(),
            sockets: paths(&["/var/run/postgresql", "/tmp"]),
            shared: paths(&["/etc/postgresql-common", "/etc/sysconfig/pgsql", "/etc"]),
        }
    }

    /// An empty variable counts as one that isn't there.
    pub(crate) fn variable(&self, name: &str) -> Option<&OsString> {
        self.variables.get(name).filter(|value| !value.is_empty())
    }
}

/// The name for the number of the user that runs this. `USER` could say anything.
fn user_name() -> Option<String> {
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let (mut memory, mut found) = (vec![0; 1 << 14], std::ptr::null_mut());
    let status = unsafe { libc::getpwuid_r(libc::geteuid(), &mut entry, memory.as_mut_ptr(), memory.len(), &mut found) };
    if status != 0 || found.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(entry.pw_name) }.to_str().ok().map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process() {
        let environment = Environment::of_process();
        assert!(environment.user.is_some_and(|user| !user.is_empty()));
        assert!(environment.variables.contains_key("PATH"));
    }
}
