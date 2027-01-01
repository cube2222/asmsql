//! `ATTACH`, which makes the tables of a [source](Source) available until the end of the session, or until `DETACH`.

#[cfg(test)]
mod tests;

use crate::{Cancel, Engine, Result, find::Opened};
use compiler::{Attach, Error, InSource};
use extension::{Asked, GivenOption, Setting, Source, SourceKind, SourceNames, WrongOption};
use futures_util::future::join_all;
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex},
    thread::park,
    time::Duration,
};
use tokio::time::timeout;

/// How long sources can take at the end.
const PATIENCE: Duration = Duration::from_secs(3);

/// Scripts that run while something is attached.
#[derive(Default)]
struct Calls {
    cancels: Vec<(usize, Cancel)>,
    next: usize,
    /// Whether the process ends as soon as all of them are over.
    is_ending: bool,
}

static CALLS: Mutex<Calls> = Mutex::new(Calls { cancels: vec![], next: 0, is_ending: false });
static CHANGED: Condvar = Condvar::new();

/// One of these. It's over once this is dropped.
pub struct Call(usize);

impl Call {
    pub fn new(cancel: &Cancel) -> Call {
        let calls = &mut *CALLS.lock().unwrap();
        calls.next += 1;
        calls.cancels.push((calls.next, cancel.clone()));
        Call(calls.next)
    }

    /// Whether the process ends after it.
    pub fn is_last(&self) -> bool {
        CALLS.lock().unwrap().is_ending
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let mut calls = CALLS.lock().unwrap();
        calls.cancels.retain(|(number, _)| *number != self.0);
        CHANGED.notify_all();
        let is_ending = calls.is_ending;
        drop(calls);
        // Whoever has started the call shouldn't go on, such as with an error about a query that was cancelled. The signal ends the process in a moment.
        while is_ending {
            park();
        }
    }
}

/// For a signal that ends the process: cancels all of these scripts, and waits until their sources have finished. Otherwise, a server could go on with a query for a long time.
pub(crate) fn finish_all() {
    let mut calls = CALLS.lock().unwrap();
    calls.is_ending = true;
    calls.cancels.iter().for_each(|(_, cancel)| cancel.cancel());
    // Cancelling a statement takes a moment as well.
    drop(CHANGED.wait_timeout_while(calls, 2 * PATIENCE, |calls| !calls.cancels.is_empty()).unwrap());
}

/// Something that was attached, and what its kind is called.
pub(crate) struct Attached {
    pub source: Arc<dyn Source>,
    names: &'static SourceNames,
}

impl Attached {
    /// Whether it has the function that a query was given to.
    pub fn check(&self, InSource { source, asked, function, .. }: &InSource) -> Result<()> {
        match self.names.query {
            _ if let Asked::Table(_) = asked => Ok(()),
            Some(own) if own == function => Ok(()),
            Some(own) => unsupported(format!("`{function}` for `{source}`. Its function is `{own}`")),
            None => unsupported(format!("`{function}` for `{source}`, because that takes no queries")),
        }
    }
}

/// What a table or a query is called in errors and plans.
pub(crate) fn shown(InSource { source, asked, function, .. }: &InSource) -> String {
    match asked {
        Asked::Table(name) => [source].into_iter().chain(name).cloned().collect::<Vec<_>>().join("."),
        Asked::Query(query) => {
            let words: Vec<&str> = query.split_whitespace().collect();
            let (start, is_long) = (words.join(" ").chars().take(LONGEST_SHOWN).collect::<String>(), words.join(" ").chars().count() > LONGEST_SHOWN);
            format!("{function}('{source}', '{start}{}')", if is_long { "..." } else { "" })
        }
    }
}

/// So many characters of a query are enough to recognize it.
const LONGEST_SHOWN: usize = 40;

fn unsupported<T>(what: String) -> Result<T> {
    Err(Error::Unsupported(what).into())
}

impl Engine {
    /// The errors never have anything from the statement in them except for the names of options, because the URL and other options can have a password.
    pub(crate) fn attach(&self, Attach { url, name, options }: &Attach, opened: &mut Opened, cancel: &Cancel) -> Result<()> {
        let all: Vec<&str> = self.sources.iter().flat_map(|kind| kind.names().schemes).copied().collect();
        let there_are = if all.is_empty() { "nothing that can be attached".to_string() } else { format!("`{}://`", all.join("://`, `")) };
        let Some(scheme) = url.split_once("://").map(|(scheme, _)| scheme.to_lowercase()) else {
            return unsupported(format!("`ATTACH` of anything but a URL. There's {there_are}"));
        };
        let has_scheme = |kind: &&Arc<dyn SourceKind>, scheme: &str| kind.names().schemes.contains(&scheme);
        let Some(kind) = self.sources.iter().find(|kind| has_scheme(kind, &scheme)) else {
            return unsupported(format!("`ATTACH` of this kind of URL. There's {there_are}"));
        };
        let mut given: Vec<GivenOption> = vec![];
        for (option, setting) in options {
            match (&option[..], setting) {
                // As in DuckDB, where it isn't always clear from the rest.
                ("type", Setting::Text(ty)) if has_scheme(&kind, &ty.to_lowercase()) => continue,
                ("type", _) => return unsupported("this `TYPE` of `ATTACH`, because its URL is of another one".into()),
                ("read_only", setting) if setting.as_bool() == Some(true) => continue,
                ("read_only", _) => return unsupported("writing to something that was attached".into()),
                _ => {}
            }
            let known = kind.names().options;
            let Some((own, _)) = known.iter().find(|(own, others)| own == option || others.contains(&&option[..])) else {
                let known: Vec<&str> = known.iter().map(|(own, _)| *own).chain(["read_only", "type"]).collect();
                return unsupported(format!("the option `{option}` of `ATTACH`. There are {}", known.join(", ")));
            };
            if given.iter().any(|other| other.name == *own) {
                return unsupported(format!("`ATTACH` with `{own}` twice"));
            }
            given.push(GivenOption { name: own, setting: setting.clone() });
        }
        if let Err(WrongOption { number, why }) = kind.check(&given) {
            return unsupported(format!("this value for `{}` of `ATTACH`. {why}", given[number].name));
        }
        opened.attached.insert(name.clone(), Attached { source: kind.attach(url, &given)?, names: kind.names() });
        opened.call.get_or_insert_with(|| Call::new(cancel));
        Ok(())
    }

    /// Nothing that they have opened is there anymore.
    pub(crate) fn finish_sources(&self, attached: HashMap<String, Attached>) {
        if !attached.is_empty() {
            _ = self.io.block_on(async { timeout(PATIENCE, join_all(attached.into_values().map(|attached| attached.source.finish()))).await });
        }
    }
}
