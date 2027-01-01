//! Files on any server: `https://example.com/data/hits.parquet`. Nobody can ask for a list of them, so there are no wildcards.
//!
//! Most servers send parts of a file, and then it's read like one on S3. But they don't have to, and each of them does something else then:
//!
//! ```text
//! the last 512 KB     a part, and how large the file is        read like a file on S3
//!                     the whole file, and that parts work      the server doesn't know what "the last" means, so the next request says where they start
//!                     the whole file                           it's kept in memory
//! ```
//!
//! A server can also say that the file is somewhere else. Requests go there right away from then on. If that doesn't work anymore, they start again at the first place, because such places
//! often only work for some minutes.

use super::{Answer, Failure, Retries, Traffic, connections::{Connections, NotConnected}, messages::Length, pace::Limit, permanent, requests::{self, Part}};
use crate::{Error, storage::{self, BoxFuture, End, InMemory, Storage}};
use ::kernels::PADDING;
use bytes::Bytes;
use ::kernels::generate::lines::LINES_SLACK;
use futures_util::future::try_join_all;
use http::{Request, StatusCode, Uri, header};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use std::{
    collections::HashMap,
    io,
    ops::Range,
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}},
    time::Duration,
};

/// How many large parts to ask for at once. That's less than for S3, which has thousands of servers for this.
const AT_ONCE: usize = 16;

/// How much of the end to read at first. Usually, a footer is in there, or the whole file.
const LAST: usize = 512 << 10;

/// The same for the start, for files with lines. The [sample](crate::lines) needs so much.
const FIRST: usize = 1 << 20;

const MOST_REDIRECTS: usize = 10;

/// No file is that large. The places in one are calculated with as many bits.
const LARGEST: u64 = 1 << 50;

/// How often to try if there isn't even a server.
const MOST_WITHOUT_SERVER: usize = 3;

/// What can't be in a URL. Everything else stays as it is, because it may be escaped already.
const NOT_IN_URLS: AsciiSet = CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'\\').add(b'^').add(b'`').add(b'{').add(b'|').add(b'}');

/// Whether it's the URL of such a file.
pub fn is_url(name: &str) -> bool {
    name.starts_with("https://") || name.starts_with("http://")
}

/// Everything that's shared between these files.
pub struct Web {
    /// How long to wait for the next bytes of a response before trying again.
    patience: Duration,
    /// How much memory all files together can take that have to be kept there, and how much they take.
    most: usize,
    held: AtomicUsize,
    /// By what comes before the path of a URL.
    servers: Mutex<HashMap<String, Arc<Server>>>,
}

/// A part of the memory for whole files.
struct Held {
    web: Arc<Web>,
    bytes: usize,
}

impl Held {
    /// It's an error if there's less left.
    fn new(web: &Arc<Web>, bytes: usize) -> Result<Held, Failure> {
        let held = Held { web: web.clone(), bytes };
        if web.held.fetch_add(bytes, Relaxed).saturating_add(bytes) <= web.most { Ok(held) } else { Err(web.is_too_large()) }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.web.held.fetch_sub(self.bytes, Relaxed);
    }
}

struct Server {
    connections: Arc<Connections>,
    traffic: Traffic,
}

impl Web {
    pub fn new(patience: Duration, most: usize) -> Arc<Web> {
        Arc::new(Web { patience, most, held: Default::default(), servers: Default::default() })
    }

    pub fn file(self: &Arc<Self>, url: &str) -> crate::Result<Arc<dyn Storage>> {
        let error = |what: &str| Error::Io { name: url.into(), source: io::Error::new(io::ErrorKind::InvalidInput, what) };
        let without_fragment = url.split('#').next().expect("there's always a first part");
        if without_fragment.split('?').next().is_some_and(|path| path.contains('*')) {
            return Err(error("wildcards don't work here, because servers can't say which files they have. There can be a list of URLs, as in `read_parquet(['https://...', 'https://...'])`"));
        }
        let place: Uri = utf8_percent_encode(without_fragment, &NOT_IN_URLS).to_string().parse().map_err(|_| error("this isn't a valid URL"))?;
        if place.authority().is_none_or(|authority| authority.as_str().contains('@')) {
            return Err(error("URLs with a user and a password aren't supported yet"));
        }
        let file = File { web: self.clone(), url: url.into(), first_place: place.clone(), place: Mutex::new(place), version: OnceLock::new(), start: OnceLock::new(), whole: OnceLock::new() };
        Ok(Arc::new(WebFile(Arc::new(file))))
    }

    fn is_too_large(&self) -> Failure {
        permanent(format!("the server only sends the whole file, which needs more memory than the limit of {} MB allows", self.most >> 20))
    }

    fn server(&self, url: &Uri) -> Result<Arc<Server>, Failure> {
        let name = format!("{}://{}", url.scheme_str().unwrap_or_default(), url.authority().map_or("", |authority| authority.as_str()));
        let mut servers = self.servers.lock().unwrap();
        if let Some(server) = servers.get(&name) {
            return Ok(server.clone());
        }
        let connections = Connections::new(url, self.patience).ok_or_else(|| permanent(format!("`{url}` isn't the URL of a server")))?;
        let server = Arc::new(Server { connections: Arc::new(connections), traffic: Traffic::new(Limit::of(AT_ONCE), self.patience) });
        servers.insert(name, server.clone());
        Ok(server)
    }
}

struct WebFile(Arc<File>);

struct File {
    web: Arc<Web>,
    /// As the query has it.
    url: String,
    first_place: Uri,
    /// Where it was the last time.
    place: Mutex<Uri>,
    /// All parts have to come from the same one. It's known after the first request.
    version: OnceLock<Version>,
    /// The first bytes, if these were read first.
    start: OnceLock<Vec<u8>>,
    /// All of it, if the server doesn't send parts.
    whole: OnceLock<(InMemory, Held)>,
}

/// What a server says about a file. It doesn't have to say anything but its size.
#[derive(Clone, Debug)]
struct Version {
    size: u64,
    tag: Option<String>,
    modified: Option<String>,
}

impl Version {
    fn new(size: u64, answer: &Answer) -> Version {
        let [tag, modified] = [header::ETAG, header::LAST_MODIFIED].map(|name| answer.header(name.as_str()).map(String::from));
        Version { size, tag, modified }
    }

    /// Whether both can be about the same file. If several servers have it, their tags can be different.
    fn is_same(&self, other: &Version) -> bool {
        let same = |a: &Option<String>, b: &Option<String>| Some(a.as_ref()? == b.as_ref()?);
        let known = [same(&self.tag, &other.tag), same(&self.modified, &other.modified)];
        self.size == other.size && (known.contains(&Some(true)) || known == [None; 2])
    }
}

/// Which part of a file to ask for, before it's known how large that is.
#[derive(Clone, Copy)]
enum Wanted {
    First(usize),
    Last(usize),
    /// Without saying how much, so the server sends all of it.
    Everything,
}

impl Wanted {
    /// If the server can't send a part, maybe it can at least send all of it.
    fn or_everything(&mut self) -> Result<Option<Got>, Failure> {
        if let Wanted::Everything = self {
            return Err(permanent("the server only sends parts of the file that nobody asked for"));
        }
        *self = Wanted::Everything;
        Ok(None)
    }
}

/// What came of that.
enum Got {
    /// The bytes of a part.
    Part(Vec<u8>),
    /// The file is in memory now.
    Whole,
}

impl File {
    /// Asks for a part of the file, wherever it is. The answer is a success, or says that there's no such part.
    async fn ask(&self, range: Option<&str>) -> Result<(Arc<Server>, Answer), Failure> {
        let mut place = self.place.lock().unwrap().clone();
        let starts_elsewhere = place != self.first_place;
        for _ in 0..MOST_REDIRECTS {
            let server = self.web.server(&place)?;
            let mut request = Request::get(&place).header(header::ACCEPT, "*/*").header(header::ACCEPT_ENCODING, "identity").header(header::USER_AGENT, concat!("asmsql/", env!("CARGO_PKG_VERSION")));
            if let Some(range) = range {
                request = request.header(header::RANGE, range);
            }
            let answer = server.traffic.send(&server.connections, &request.body(Bytes::new()).map_err(permanent)?, true).await?;
            let status = answer.response.status();
            if status.is_success() || status == StatusCode::RANGE_NOT_SATISFIABLE {
                *self.place.lock().unwrap() = place;
                return Ok((server, answer));
            }
            let next = answer.header(header::LOCATION.as_str()).filter(|_| status.is_redirection()).map(|next| resolved(&place, next)).transpose()?;
            answer.leave_out().await;
            if let Some(next) = next {
                place = next;
                continue;
            }
            *self.place.lock().unwrap() = self.first_place.clone();
            let is_busy = status.is_server_error() || [StatusCode::TOO_MANY_REQUESTS, StatusCode::REQUEST_TIMEOUT].contains(&status);
            let what = match status {
                StatusCode::NOT_FOUND | StatusCode::GONE => format!("the server doesn't have this file (HTTP status {status})"),
                _ => format!("HTTP status {status}"),
            };
            return Err(Failure { error: io::Error::other(what), temporary: is_busy || starts_elsewhere, overloaded: is_busy });
        }
        Err(permanent("the server says again and again that the file is somewhere else"))
    }

    /// Finds out how large the file is, together with some of its bytes.
    async fn open(&self, mut wanted: Wanted) -> io::Result<Got> {
        let len = if let Wanted::First(len) | Wanted::Last(len) = wanted { len } else { requests::PART };
        let server = self.web.server(&self.first_place).map_err(|failure| failure.error)?;
        let _permit = server.traffic.permit(len).await;
        let (mut retries, mut attempts) = (Retries::default(), 1);
        loop {
            match self.try_open(&mut wanted).await {
                Ok(Some(got)) => return Ok(got),
                // Something else is wanted now.
                Ok(None) => {}
                // It's probably only a mistake in the URL.
                Err(failure) if failure.error.get_ref().is_some_and(|error| error.is::<NotConnected>()) && attempts == MOST_WITHOUT_SERVER => return Err(failure.error),
                Err(failure) => {
                    attempts += 1;
                    retries.after(failure).await?;
                }
            }
        }
    }

    async fn try_open(&self, wanted: &mut Wanted) -> Result<Option<Got>, Failure> {
        let size = self.version.get().map(|version| version.size);
        let range = match (*wanted, size) {
            (Wanted::Everything, _) => None,
            // There's no way to ask for nothing.
            (_, Some(0)) => return Ok(Some(Got::Part(vec![]))),
            (Wanted::First(len), _) => Some(format!("bytes=0-{}", len.max(1) - 1)),
            (Wanted::Last(len), None) => Some(format!("bytes=-{}", len.max(1))),
            (Wanted::Last(len), Some(size)) => Some(format!("bytes={}-{}", size.saturating_sub(len.max(1) as u64), size - 1)),
        };
        let (server, mut answer) = self.ask(range.as_deref()).await?;
        let status = answer.response.status();
        if status != StatusCode::PARTIAL_CONTENT {
            // Such as "bytes */200", if it can't make sense of the range.
            let of_range = answer.header(header::CONTENT_RANGE.as_str()).and_then(|range| range.rsplit('/').next()?.parse::<u64>().ok());
            let of_body = if let Length::Known(len) = *answer.response.body() { Some(len as u64) } else { None };
            let has_parts = answer.header(header::ACCEPT_RANGES.as_str()).is_some_and(|unit| unit.eq_ignore_ascii_case("bytes"));
            let known = if status == StatusCode::RANGE_NOT_SATISFIABLE { of_range } else { of_body.filter(|size| has_parts && *size > LAST as u64) };
            if let (Some(known), Wanted::Last(_), None) = (known, *wanted, size) {
                // It can only count from the start. Nobody reads the rest of this answer, so its connection is closed.
                self.note(Version::new(known, &answer))?;
                return Ok(None);
            }
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                return wanted.or_everything();
            }
            // If it says how large it is, several of them can't take the same memory.
            let held = Held::new(&self.web, of_body.map_or(0, |size| usize::try_from(size).unwrap_or(usize::MAX / 2)))?;
            let most = if of_body.is_some() { usize::MAX } else { self.web.most.saturating_sub(self.web.held.load(Relaxed)) };
            let received = answer.body(most).await;
            if received.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::FileTooLarge) {
                return Err(self.web.is_too_large());
            }
            let version = Version::new(received.as_ref().map_or(0, |bytes| bytes.len() as u64), &answer);
            let bytes = server.traffic.finish(answer, received)?;
            self.note(version)?;
            let held = if of_body.is_some() { held } else { Held::new(&self.web, bytes.len())? };
            self.whole.get_or_init(|| (InMemory::new(self.url.clone(), bytes, PADDING.max(LINES_SLACK)), held));
            return Ok(Some(Got::Whole));
        }
        let Some((start, Some(size))) = answer.header(header::CONTENT_RANGE.as_str()).and_then(part_of) else {
            // It doesn't say how large the file is.
            return wanted.or_everything();
        };
        let expected = match *wanted {
            Wanted::Last(len) => size.saturating_sub(len.max(1) as u64)..size,
            Wanted::First(len) => 0..size.min(len.max(1) as u64),
            Wanted::Everything => 0..size,
        };
        self.note(Version::new(size, &answer))?;
        let len = (expected.end - expected.start) as usize;
        let received = if start == expected.start { answer.body(len).await } else { return Err(permanent(ANOTHER_RANGE)) };
        if received.as_ref().map_or_else(|error| error.kind() == io::ErrorKind::FileTooLarge, |bytes| bytes.len() != len) {
            return Err(permanent(ANOTHER_RANGE));
        }
        let bytes = server.traffic.finish(answer, received)?;
        Ok(Some(Got::Part(bytes)))
    }

    /// Notes which version of the file it is. It's an error if there was another one before.
    fn note(&self, version: Version) -> Result<(), Failure> {
        if version.size > LARGEST {
            return Err(permanent(format!("the server says that the file has {} bytes", version.size)));
        }
        if self.version.get_or_init(|| version.clone()).is_same(&version) { Ok(()) } else { Err(permanent("the file was replaced while reading it")) }
    }

    /// Reads a part. If it fails in the middle, it continues from there.
    async fn read(&self, mut part: Part<'_>) -> io::Result<()> {
        let server = self.web.server(&self.first_place).map_err(|failure| failure.error)?;
        let _permit = server.traffic.permit((part.range.end - part.range.start) as usize).await;
        let mut retries = Retries::default();
        loop {
            let start = part.range.start;
            match self.try_read(&mut part).await {
                Ok(()) => return Ok(()),
                Err(failure) => retries.after(failure).await?,
            }
            if part.range.start > start {
                retries = Retries::default();
            }
        }
    }

    async fn try_read(&self, part: &mut Part<'_>) -> Result<(), Failure> {
        let Range { start, end } = part.range;
        let (server, mut answer) = self.ask(Some(&format!("bytes={start}-{}", end - 1))).await?;
        let of_part = answer.header(header::CONTENT_RANGE.as_str()).and_then(part_of).filter(|_| answer.response.status() == StatusCode::PARTIAL_CONTENT);
        let Some((from, size)) = of_part else { return Err(permanent(ANOTHER_RANGE)) };
        self.note(Version::new(size.unwrap_or(self.size()), &answer))?;
        let len = (end - start) as usize;
        let received = match *answer.response.body() {
            _ if from != start => return Err(permanent(ANOTHER_RANGE)),
            Length::Known(known) if known != len => return Err(permanent(ANOTHER_RANGE)),
            Length::Known(_) => part.fill(&mut answer.connection).await,
            // It has to be put together first.
            _ => {
                let bytes = answer.body(len).await?;
                if bytes.len() != len {
                    return Err(permanent(ANOTHER_RANGE));
                }
                part.fill_from(&bytes);
                Ok(())
            }
        };
        server.traffic.finish(answer, received)
    }

    fn size(&self) -> u64 {
        self.version.get().expect("the size is asked for first").size
    }
}

const ANOTHER_RANGE: &str = "the server returned another range than the requested one";

/// Where a part starts, and how large the file is, if the server says so: "bytes 100-199/200"
fn part_of(range: &str) -> Option<(u64, Option<u64>)> {
    let (range, size) = range.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    Some((range.split('-').next()?.trim().parse().ok()?, size.parse().ok()))
}

/// Where a redirect leads to. That can be a whole URL, or only a part of one.
fn resolved(place: &Uri, next: &str) -> Result<Uri, Failure> {
    let next = utf8_percent_encode(next.split('#').next().expect("there's always a first part"), &NOT_IN_URLS).to_string();
    let (scheme, authority) = (place.scheme_str().unwrap_or_default(), place.authority().map_or("", |authority| authority.as_str()));
    let whole = if is_url(&next.to_ascii_lowercase()) {
        next.clone()
    } else if next.starts_with("//") {
        format!("{scheme}:{next}")
    } else if next.starts_with('/') {
        format!("{scheme}://{authority}{next}")
    } else {
        let mut folders: Vec<&str> = place.path().rsplit_once('/').map_or("", |(folders, _)| folders).split('/').skip(1).collect();
        let mut next = &next[..];
        while let Some((first, rest)) = next.split_once('/').filter(|(first, _)| [".", ".."].contains(first)) {
            if first == ".." {
                folders.pop();
            }
            next = rest;
        }
        folders.push(next);
        format!("{scheme}://{authority}/{}", folders.join("/"))
    };
    let whole: Uri = whole.parse().map_err(|_| permanent(format!("the server says that the file is at `{next}`, which isn't a valid URL")))?;
    if scheme == "https" && whole.scheme_str() != Some("https") {
        return Err(permanent(format!("the server says that the file is at `{whole}`, where anybody could read and change it on the way")));
    }
    Ok(whole)
}

impl Storage for WebFile {
    fn name(&self) -> String {
        self.0.url.clone()
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn version(&self) -> Vec<u8> {
        // Its size alone says too little.
        let known = self.0.version.get().filter(|version| version.tag.is_some() || version.modified.is_some());
        known.map_or(vec![], |version| format!("{version:?}").into())
    }

    fn held(&self) -> usize {
        self.0.whole.get().map_or(0, |(whole, _)| whole.len())
    }

    fn first_read(&self) -> usize {
        LAST
    }

    /// This also reads the first bytes, because those are needed next.
    fn size(&self) -> BoxFuture<io::Result<u64>> {
        let file = self.0.clone();
        Box::pin(async move {
            if file.version.get().is_none() && let Got::Part(start) = file.open(Wanted::First(FIRST)).await? {
                file.start.get_or_init(|| start);
            }
            Ok(file.size())
        })
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let file = self.0.clone();
        Box::pin(async move {
            if file.whole.get().is_none() && let Got::Part(bytes) = file.open(Wanted::Last(len)).await? {
                let bytes = if len == 0 { vec![] } else { bytes };
                return Ok(End { size: file.size(), bytes: bytes.into() });
            }
            file.whole.get().expect("it's in memory").0.read_end(len).await
        })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let file = self.0.clone();
        Box::pin(async move {
            if let Some((whole, _)) = file.whole.get() {
                return whole.read(ranges).await;
            }
            let start = file.start.get().map_or(&[][..], |start| &start[..]);
            let mut left = vec![];
            for (range, buffer) in &mut ranges {
                let len = (range.end - range.start) as usize;
                match start.get(range.start as usize..range.end as usize) {
                    Some(bytes) => buffer[..len].copy_from_slice(bytes),
                    None => left.push((range.start, &mut buffer[..len])),
                }
            }
            try_join_all(requests::plan(left).into_iter().map(|part| file.read(part))).await?;
            Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect())
        })
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<storage::FileBytes> {
        self.0.whole.get()?.0.cached(range, padding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(part_of("bytes 100-199/200"), Some((100, Some(200))));
        assert_eq!(part_of("bytes 0-0/*"), Some((0, None)));
        assert_eq!(part_of("bytes */200"), None);
        assert_eq!(part_of("lines 1-2/3"), None);
    }

    #[test]
    fn redirects() {
        let place: Uri = "https://a.com/x/y.csv?z=1".parse().unwrap();
        let to = |next: &str| resolved(&place, next).map(|url| url.to_string()).map_err(|failure| failure.error.to_string());
        assert_eq!(to("https://b.com:81/c?d#e").unwrap(), "https://b.com:81/c?d");
        assert_eq!(to("//b.com/c").unwrap(), "https://b.com/c");
        assert_eq!(to("/c d").unwrap(), "https://a.com/c%20d");
        assert_eq!(to("c.csv").unwrap(), "https://a.com/x/c.csv");
        assert_eq!(to("./../../c/../d.csv").unwrap(), "https://a.com/c/../d.csv");
        assert!(to("http://a.com/x").unwrap_err().contains("anybody could read"));
    }

    #[test]
    fn versions() {
        let version = |size, tag: Option<&str>, modified: Option<&str>| Version { size, tag: tag.map(String::from), modified: modified.map(String::from) };
        assert!(version(1, None, None).is_same(&version(1, None, None)));
        assert!(!version(1, Some("a"), None).is_same(&version(2, Some("a"), None)));
        assert!(!version(1, Some("a"), None).is_same(&version(1, Some("b"), None)));
        // Two servers with the same file.
        assert!(version(1, Some("a"), Some("Monday")).is_same(&version(1, Some("b"), Some("Monday"))));
        assert!(!version(1, None, Some("Monday")).is_same(&version(1, None, Some("Sunday"))));
    }
}
