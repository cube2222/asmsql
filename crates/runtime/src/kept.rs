//! What a session keeps of files once they were read, so that the next query doesn't have to open them again: what their formats have found out, such as the footers of Parquet files. Files can change
//! between two queries, so each one finds them again, and compares their versions:
//!
//! - **On this machine,** opening a file and asking for its size, its times and its number takes a few microseconds. What's in its footer takes longer. Nothing here keeps a local file open. Otherwise, its
//!   place on the disk wouldn't be free once somebody deletes it, and with many tables, there could be too many open files.
//! - **On S3 and the web,** listing a folder says which version each file has. For a single file, that takes a small request, which is never more than opening it. Small files stay as a whole, and so do
//!   the tables that were made of them, because finding out which columns a CSV file has takes more requests.
//!
//! All of it together has a limit. What was used longest ago goes first.

use crate::{Result, Table, file_columns::Folders, storage::LocalFile};
use compiler::FileSource;
use extension::{Content, OpenFile, Storage};
use std::{
    collections::{BTreeMap, HashMap},
    fs::Metadata,
    os::unix::fs::MetadataExt,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub struct Kept {
    /// In bytes.
    most: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// By the way in which they're read, and their names.
    files: HashMap<Arc<str>, HashMap<String, KeptFile>>,
    tables: Vec<KeptTable>,
    /// About how much memory all of them take.
    bytes: usize,
    /// The number of the current script.
    script: u64,
}

struct KeptFile {
    version: Vec<u8>,
    /// Only if it isn't on this machine.
    file: Option<Arc<dyn Storage>>,
    size: u64,
    content: Arc<dyn Content>,
    again: Option<u64>,
    /// How much of it is in memory, see [`Opening`](crate::opening::Opening).
    taken: usize,
    /// The last script that has used it.
    used: u64,
}

struct KeptTable {
    source: FileSource,
    table: Arc<Table>,
    /// The table that said what the columns are.
    like: Option<Arc<Table>>,
    used: u64,
}

/// What an entry takes besides its content: names, versions, and places in lists.
const OVERHEAD: usize = 500;

/// If a file was changed right before it was opened, it could change again without getting another time. Some systems only count every second one.
const TOO_RECENT: Duration = Duration::from_secs(2);

impl KeptFile {
    fn bytes(&self) -> usize {
        OVERHEAD + self.content.memory() + self.taken + self.file.as_ref().map_or(0, |file| file.held())
    }
}

impl KeptTable {
    /// Its files count themselves, and a table has about as much about each of them again.
    fn bytes(&self) -> usize {
        OVERHEAD * (1 + self.table.as_files().files().len())
    }
}

impl Kept {
    pub fn new(most: usize) -> Kept {
        Kept { most, state: Mutex::default() }
    }

    /// Once a script is over, its files only stay if there's room for them.
    pub fn end_script(&self) {
        let state = &mut *self.state.lock().unwrap();
        // Some contents grow while they are used.
        state.bytes = state.files.values().flat_map(HashMap::values).map(KeptFile::bytes).chain(state.tables.iter().map(KeptTable::bytes)).sum();
        if state.bytes > self.most {
            state.shrink(self.most);
        }
        state.script += 1;
    }

    fn added(&self, state: &mut State, bytes: usize) {
        state.bytes += bytes;
        if state.bytes > self.most {
            // With some room for the next ones, because this goes through all of them.
            state.shrink(self.most / 4 * 3);
        }
    }
}

impl State {
    /// Removes what was used longest ago, until the others don't take more than this.
    fn shrink(&mut self, most: usize) {
        let mut by_script = BTreeMap::<u64, usize>::new();
        let files = self.files.values().flat_map(HashMap::values).map(|file| (file.used, file.bytes()));
        files.chain(self.tables.iter().map(|table| (table.used, table.bytes()))).for_each(|(used, bytes)| *by_script.entry(used).or_default() += bytes);
        let mut left = most;
        for room in by_script.values_mut().rev() {
            *room = left.min(*room);
            left -= *room;
        }
        self.bytes = most - left;
        let mut has_room = |used: u64, bytes: usize| {
            let room = by_script.get_mut(&used).expect("each of them was counted");
            let fits = bytes <= *room;
            if fits { *room -= bytes }
            fits
        };
        self.files.values_mut().for_each(|files| files.retain(|_, file| has_room(file.used, file.bytes())));
        self.tables.retain(|table| has_room(table.used, table.bytes()));
    }
}

/// The part of it for files that are read in the same way.
#[derive(Clone)]
pub struct KeptOf {
    kept: Arc<Kept>,
    way: Arc<str>,
}

impl KeptOf {
    pub fn new(kept: Arc<Kept>, source: &FileSource, by_name: bool) -> KeptOf {
        KeptOf { kept, way: format!("{} {by_name} {:?}", source.format, source.options.own).into() }
    }

    /// For files that nobody keeps.
    pub fn nothing() -> KeptOf {
        KeptOf { kept: Arc::new(Kept::new(0)), way: "".into() }
    }

    /// Whether nothing comes after the current script, so that nobody has to look for anything.
    fn is_off(&self) -> bool {
        self.kept.most == 0
    }

    fn has(&self, name: &str) -> bool {
        self.kept.state.lock().unwrap().files.get(&self.way).is_some_and(|files| files.contains_key(name))
    }

    /// The file with this name, if it still has this version.
    fn get<T>(&self, name: &str, version: &[u8], found: impl FnOnce(&KeptFile) -> T) -> Option<T> {
        let state = &mut *self.kept.state.lock().unwrap();
        let file = state.files.get_mut(&self.way)?.get_mut(name).filter(|file| !version.is_empty() && file.version == version)?;
        file.used = state.script;
        Some(found(file))
    }

    fn add(&self, name: String, file: KeptFile) {
        if file.version.is_empty() {
            return;
        }
        let (state, bytes) = (&mut *self.kept.state.lock().unwrap(), file.bytes());
        let file = KeptFile { used: state.script, ..file };
        if let Some(before) = state.files.entry(self.way.clone()).or_default().insert(name, file) {
            state.bytes = state.bytes.saturating_sub(before.bytes());
        }
        self.kept.added(state, bytes);
    }

    /// What's known about a file on this machine that somebody has opened right now.
    pub fn local(&self, file: &LocalFile) -> Option<impl FnOnce(Arc<dyn Storage>) -> OpenFile + use<>> {
        if self.is_off() {
            return None;
        }
        let (size, content, again) = self.get(&file.name(), &version(&file.metadata().ok()?)?, |kept| (kept.size, kept.content.clone(), kept.again))?;
        Some(move |file| OpenFile { file, size, content, again })
    }

    pub fn add_local(&self, file: &LocalFile, opened: &OpenFile) {
        if self.is_off() {
            return;
        }
        let Some(version) = file.metadata().ok().as_ref().and_then(version) else { return };
        self.add(file.name(), KeptFile { version, file: None, size: opened.size, content: opened.content.clone(), again: opened.again, taken: 0, used: 0 });
    }

    /// The same for a file from somewhere else, and how much of it is in memory. If nobody knows its version, this asks for it.
    pub async fn remote(&self, file: &Arc<dyn Storage>) -> Option<(OpenFile, usize)> {
        let name = file.name();
        if !self.has(&name) {
            return None;
        }
        if file.version().is_empty() {
            // If that fails, opening it does as well, and says why.
            file.size().await.ok()?;
        }
        self.get(&name, &file.version(), |kept| {
            let opened = OpenFile { file: kept.file.clone().expect("it isn't on this machine"), size: kept.size, content: kept.content.clone(), again: kept.again };
            (opened, kept.taken)
        })
    }

    pub fn add_remote(&self, file: &Arc<dyn Storage>, opened: &OpenFile, taken: usize) {
        if file.is_repeatable() && !self.is_off() {
            self.add(file.name(), KeptFile { version: file.version(), file: Some(opened.file.clone()), size: opened.size, content: opened.content.clone(), again: opened.again, taken, used: 0 });
        }
    }

    /// A table of exactly these files, or the one that `make` makes of them. `like` says what the columns are. Only those without any local files are kept.
    pub async fn table(&self, source: &FileSource, files: &[OpenFile], folders: &Folders, like: Option<&Arc<Table>>, make: impl Future<Output = Result<Table>>) -> Result<Arc<Table>> {
        let is_same = |kept: &KeptTable| {
            let table = kept.table.as_files();
            let has_files = table.files().len() == files.len() && table.files().iter().zip(files).all(|(own, file)| Arc::ptr_eq(own, &file.file));
            has_files && kept.source == *source && table.folders() == *folders && kept.like.as_ref().map(Arc::as_ptr) == like.map(Arc::as_ptr)
        };
        {
            let state = &mut *self.kept.state.lock().unwrap();
            if let Some(kept) = state.tables.iter_mut().find(|kept| is_same(kept)) {
                kept.used = state.script;
                return Ok(kept.table.clone());
            }
        }
        let table = Arc::new(make.await?);
        if !self.is_off() && files.iter().all(|file| file.file.is_remote() && file.file.is_repeatable()) {
            let state = &mut *self.kept.state.lock().unwrap();
            let kept = KeptTable { source: source.clone(), table: table.clone(), like: like.cloned(), used: state.script };
            let bytes = kept.bytes();
            state.tables.push(kept);
            self.kept.added(state, bytes);
        }
        Ok(table)
    }
}

/// The version of a file on this machine. `None` if it was changed a moment ago. Its number is another one if somebody puts another file in its place, which can have the same size and time.
fn version(file: &Metadata) -> Option<Vec<u8>> {
    let changed = UNIX_EPOCH + Duration::new(file.ctime().try_into().ok()?, file.ctime_nsec() as u32);
    let is_old = SystemTime::now().duration_since(changed).is_ok_and(|age| age > TOO_RECENT);
    let numbers = [file.dev(), file.ino(), file.len(), file.mtime() as u64, file.mtime_nsec() as u64, file.ctime() as u64, file.ctime_nsec() as u64];
    is_old.then(|| numbers.map(u64::to_le_bytes).concat())
}
