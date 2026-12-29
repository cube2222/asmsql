//! A small server that works like S3, but can be slow and unreliable.

use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

/// What happens to a request.
#[derive(Clone, Copy, Debug)]
pub enum Answer {
    /// The right answer, after a while.
    After(Duration),
    Status(u16),
    /// Nothing, ever.
    Hang,
    /// Closes the connection without an answer.
    Close,
    /// Closes it after half of the body.
    BreakOff,
    /// Stops sending after half of the body, but keeps the connection open.
    Stall,
    /// Closes the connection after the right answer, without announcing it.
    Last,
    /// An answer that starts as if everything was fine, and then says that it wasn't.
    LateError,
}

pub const NOW: Answer = Answer::After(Duration::ZERO);

/// Decides about a request by its number and range, which is empty for listings and errors. If it writes something, the range has the size of that.
type Plan = Box<dyn Fn(usize, Range<usize>) -> Answer + Send + Sync>;

pub struct Shared {
    pub files: Mutex<BTreeMap<String, Arc<Vec<u8>>>>,
    /// How many keys a page of a listing has at most.
    page: usize,
    plan: Mutex<Plan>,
    requests: AtomicUsize,
    /// The path and range of every request for a file.
    pub reads: Mutex<Vec<(String, Range<usize>)>>,
    pub lists: AtomicUsize,
    /// The prefixes of all listings.
    pub listed: Mutex<Vec<String>>,
    pub connections: AtomicUsize,
    /// Requests that aren't answered yet, and the most bytes that were requested at once, without
    /// repetitions.
    pub in_progress: Mutex<Vec<(String, Range<usize>)>>,
    pub most: AtomicUsize,
    /// Everything that was changed, such as `PUT /bucket/x?partNumber=1`, without the number of the upload.
    pub changes: Mutex<Vec<String>>,
    /// Uploads that are neither finished nor cancelled, by their numbers.
    pub uploads: Mutex<BTreeMap<String, Pending>>,
    /// How many parts a file was uploaded in.
    parts: Mutex<BTreeMap<String, usize>>,
}

/// A file that consists of parts, which have numbers.
#[derive(Default)]
pub struct Pending {
    key: String,
    parts: BTreeMap<usize, Vec<u8>>,
}

/// The fewest bytes that a part needs, unless it's the last one. S3 wants 5 MB.
pub const LEAST_PART: usize = 5000;

pub struct Server {
    pub shared: Arc<Shared>,
    pub url: String,
    /// Stops the server on drop.
    _runtime: tokio::runtime::Runtime,
}

impl std::ops::Deref for Server {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.shared
    }
}

impl Server {
    pub fn start(files: impl IntoIterator<Item = (String, Vec<u8>)>, page: usize) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let shared = Arc::new(Shared {
            files: Mutex::new(files.into_iter().map(|(key, bytes)| (key, Arc::new(bytes))).collect()),
            page,
            plan: Mutex::new(Box::new(|_, _| NOW)),
            requests: Default::default(),
            reads: Default::default(),
            lists: Default::default(),
            listed: Default::default(),
            connections: Default::default(),
            in_progress: Default::default(),
            most: Default::default(),
            changes: Default::default(),
            uploads: Default::default(),
            parts: Default::default(),
        });
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepting = shared.clone();
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepting.connections.fetch_add(1, SeqCst);
                let shared = accepting.clone();
                // It ends when the client closes the connection.
                tokio::spawn(async move { serve(&shared, stream).await });
            }
        });
        Server { shared, url, _runtime: runtime }
    }
}

impl Shared {
    /// Counts requests from zero again, and answers them according to the plan.
    pub fn answer(&self, plan: impl Fn(usize) -> Answer + Send + Sync + 'static) {
        self.answer_ranges(move |i, _| plan(i));
    }

    pub fn answer_ranges(&self, plan: impl Fn(usize, Range<usize>) -> Answer + Send + Sync + 'static) {
        *self.plan.lock().unwrap() = Box::new(plan);
        self.requests.store(0, SeqCst);
        self.reads.lock().unwrap().clear();
        self.lists.store(0, SeqCst);
        self.listed.lock().unwrap().clear();
        self.connections.store(0, SeqCst);
        self.most.store(0, SeqCst);
        self.changes.lock().unwrap().clear();
    }

    /// The ranges that were read, without repetitions. If the machine is busy, some requests are sent twice.
    pub fn ranges(&self) -> Vec<(String, Range<usize>)> {
        let mut reads = self.reads.lock().unwrap().clone();
        reads.sort_by_key(|(key, range)| (key.clone(), range.start, range.end));
        reads.dedup();
        reads
    }

    /// Status, extra headers, body, and the range that it is.
    fn respond(&self, target: &str, headers: &BTreeMap<String, String>) -> (u16, String, Vec<u8>, Range<usize>) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let Some(key) = unescape(path).strip_prefix("/bucket/").map(String::from) else { return error(404, "NoSuchBucket") };
        if key.is_empty() {
            self.lists.fetch_add(1, SeqCst);
            return (200, String::new(), self.list(query).into_bytes(), 0..0);
        }
        let Some(file) = self.files.lock().unwrap().get(&key).cloned() else { return error(404, "NoSuchKey") };
        let etag = self.etag(&key, &file);
        if file.is_empty() {
            return error(416, "InvalidRange");
        }
        if headers.get("if-match").is_some_and(|expected| *expected != etag) {
            return error(412, "PreconditionFailed");
        }
        let (start, end) = headers["range"].strip_prefix("bytes=").unwrap().split_once('-').unwrap();
        let range = match start.parse::<usize>() {
            Ok(start) => start..end.parse::<usize>().unwrap() + 1,
            Err(_) => file.len().saturating_sub(end.parse().unwrap())..file.len(),
        };
        self.reads.lock().unwrap().push((key, range.clone()));
        let head = format!("content-range: bytes {}-{}/{}\r\netag: {etag}\r\n", range.start, range.end - 1, file.len());
        (206, head, file[range.clone()].to_vec(), range)
    }

    /// The same for a request that changes something.
    fn change(&self, method: &str, target: &str, body: Vec<u8>) -> (u16, String, Vec<u8>, Range<usize>) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let Some(key) = unescape(path).strip_prefix("/bucket/").map(String::from) else { return error(404, "NoSuchBucket") };
        self.changes.lock().unwrap().push(format!("{method} {}", target.split("uploadId=").next().unwrap().trim_end_matches(['?', '&'])));
        let (range, id) = (0..body.len(), parameter(query, "uploadId"));
        let mut uploads = self.uploads.lock().unwrap();
        if method == "PUT" && query.is_empty() {
            self.parts.lock().unwrap().remove(&key);
            self.files.lock().unwrap().insert(key, Arc::new(body));
            return (200, String::new(), vec![], range);
        }
        if method == "POST" && query == "uploads=" {
            // They can have characters that are special in a URL.
            let id = format!("+{}/=", self.requests.load(SeqCst));
            uploads.insert(id.clone(), Pending { key, ..Pending::default() });
            let xml = format!("<InitiateMultipartUploadResult><Bucket>bucket</Bucket><UploadId>{id}</UploadId></InitiateMultipartUploadResult>");
            return (200, String::new(), xml.into_bytes(), range);
        }
        let Some(upload) = uploads.get_mut(&id).filter(|upload| upload.key == key) else { return error(404, "NoSuchUpload") };
        let etag = |part: &[u8]| format!("\"{:x}\"", part.iter().fold(part.len(), |hash, byte| hash.wrapping_mul(31).wrapping_add(*byte as usize)));
        match method {
            "PUT" => {
                let number: usize = parameter(query, "partNumber").parse().unwrap();
                assert!((1..=10_000).contains(&number));
                let head = format!("etag: {}\r\n", etag(&body));
                upload.parts.insert(number, body);
                (200, head, vec![], range)
            }
            "POST" => {
                let expected: String = upload.parts.iter().map(|(number, part)| format!("<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>", etag(part))).collect();
                if upload.parts.is_empty() || String::from_utf8(body).unwrap() != format!("<CompleteMultipartUpload>{expected}</CompleteMultipartUpload>") {
                    return error(400, "InvalidPart");
                }
                if upload.parts.values().rev().skip(1).any(|part| part.len() < LEAST_PART) {
                    return error(400, "EntityTooSmall");
                }
                let parts = uploads.remove(&id).unwrap().parts;
                self.parts.lock().unwrap().insert(key.clone(), parts.len());
                self.files.lock().unwrap().insert(key, Arc::new(parts.into_values().flatten().collect()));
                (200, String::new(), b"<CompleteMultipartUploadResult></CompleteMultipartUploadResult>".to_vec(), range)
            }
            "DELETE" => {
                uploads.remove(&id);
                (204, String::new(), vec![], range)
            }
            other => panic!("nobody needs {other}"),
        }
    }

    /// Every version of a file has its own address. A checksum of a large file for every request would take so long that they time out on a busy machine.
    fn etag(&self, key: &str, file: &Arc<Vec<u8>>) -> String {
        let parts = self.parts.lock().unwrap().get(key).map_or(String::new(), |parts| format!("-{parts}"));
        format!("\"{:p}{parts}\"", Arc::as_ptr(file))
    }

    fn list(&self, query: &str) -> String {
        let (prefix, after) = (parameter(query, "prefix"), parameter(query, "start-after"));
        assert_eq!(parameter(query, "list-type"), "2");
        let most = parameter(query, "max-keys").parse().map_or(self.page, |most: usize| most.min(self.page));
        let delimiter = parameter(query, "delimiter");
        let files = self.files.lock().unwrap();
        let mut matching = files.iter().filter(|(key, _)| key.starts_with(&prefix) && **key > after).peekable();
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
        let mut folders = String::new();
        for _ in 0..most {
            let Some((key, bytes)) = matching.next() else { break };
            let escaped = |key: &str| key.replace('&', "&amp;").replace('<', "&lt;");
            if let Some(end) = key[prefix.len()..].find('/').filter(|_| !delimiter.is_empty()) {
                // All keys in there are a single result.
                let folder = &key[..prefix.len() + end + 1];
                while matching.next_if(|(key, _)| key.starts_with(folder)).is_some() {}
                folders += &format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", escaped(folder));
                continue;
            }
            let etag = self.etag(key, bytes).replace('"', "&quot;");
            xml += &format!("<Contents><Key>{}</Key><ETag>{etag}</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>", escaped(key), bytes.len());
        }
        self.listed.lock().unwrap().push(prefix.clone());
        xml + &format!("{folders}<IsTruncated>{}</IsTruncated></ListBucketResult>", matching.next().is_some())
    }
}

fn error(status: u16, code: &str) -> (u16, String, Vec<u8>, Range<usize>) {
    let xml = format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>That's what it says.</Message></Error>");
    (status, String::new(), xml.into_bytes(), 0..0)
}

fn parameter(query: &str, name: &str) -> String {
    query.split('&').find_map(|p| Some(unescape(p.strip_prefix(name)?.strip_prefix('=')?))).unwrap_or_default()
}

fn unescape(text: &str) -> String {
    let mut parts = text.split('%');
    let mut bytes = parts.next().unwrap().as_bytes().to_vec();
    for part in parts {
        bytes.push(u8::from_str_radix(&part[..2], 16).unwrap());
        bytes.extend(&part.as_bytes()[2..]);
    }
    String::from_utf8(bytes).unwrap()
}

/// A request that's in progress until it's answered or the client is gone.
struct InProgress<'a>(&'a Shared, (String, Range<usize>));

impl<'a> InProgress<'a> {
    fn new(shared: &'a Shared, target: &str, range: Range<usize>) -> Self {
        let mut all = shared.in_progress.lock().unwrap();
        all.push((target.into(), range));
        // With very many, that would take longer than answering them.
        if all.len() < 200 {
            let different = all.iter().enumerate().filter(|(i, request)| !all[..*i].contains(request));
            shared.most.fetch_max(different.map(|(_, (_, range))| range.len()).sum(), SeqCst);
        }
        InProgress(shared, all.last().unwrap().clone())
    }
}

impl Drop for InProgress<'_> {
    fn drop(&mut self) {
        let mut all = self.0.in_progress.lock().unwrap();
        let at = all.iter().position(|request| *request == self.1).unwrap();
        all.swap_remove(at);
    }
}

async fn serve(shared: &Shared, stream: TcpStream) -> Option<()> {
    let mut stream = BufReader::new(stream);
    loop {
        let mut lines = vec![];
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await.ok().filter(|n| *n > 0)?;
            match line.trim_end() {
                "" => break,
                line => lines.push(line.to_string()),
            }
        }
        let (method, target) = lines[0].strip_suffix(" HTTP/1.1").unwrap().split_once(' ').unwrap();
        let headers: BTreeMap<String, String> = lines[1..].iter().map(|line| line.split_once(": ").map(|(name, value)| (name.to_string(), value.to_string())).unwrap()).collect();
        let is_change = method != "GET";
        let mut sent = vec![0; headers.get("content-length").map_or(0, |len| len.parse().unwrap())];
        assert!(is_change || sent.is_empty());
        assert!(!matches!(method, "PUT" | "POST") || headers.contains_key("content-length"));
        stream.read_exact(&mut sent).await.ok()?;
        let plan = |range: &Range<usize>| (shared.plan.lock().unwrap())(shared.requests.fetch_add(1, SeqCst), range.clone());
        let (answer, (mut status, mut head, mut body, range)) = if is_change {
            let range = 0..sent.len();
            let answer = plan(&range);
            // If only the answer gets lost, the change happens anyway.
            let is_refused = matches!(answer, Answer::Status(_) | Answer::LateError);
            (answer, if is_refused { (200, String::new(), vec![], range) } else { shared.change(method, target, sent) })
        } else {
            let response = shared.respond(target, &headers);
            (plan(&response.3), response)
        };
        match answer {
            Answer::Status(other) => (status, head, body, _) = error(other, "SlowDown"),
            Answer::LateError => (status, body) = (200, error(500, "InternalError").2),
            _ => {}
        }
        let _in_progress = InProgress::new(shared, target, range.clone());
        let wait = async {
            match answer {
                Answer::After(delay) => tokio::time::sleep(delay).await,
                Answer::Hang => std::future::pending().await,
                _ => {}
            }
        };
        // Notices if the client closes the connection while it waits.
        tokio::select! {
            () = wait => {}
            _ = stream.read_u8() => return None,
        }
        if matches!(answer, Answer::Close) {
            return None;
        }
        // Listings of S3 come in chunks as well.
        let chunked = target.starts_with("/bucket/?") && !is_change;
        let length = if chunked { "transfer-encoding: chunked".into() } else { format!("content-length: {}", body.len()) };
        let mut response = format!("HTTP/1.1 {status} Status\r\n{head}{length}\r\n\r\n").into_bytes();
        let start = response.len();
        if chunked {
            for chunk in body.chunks(1000) {
                response.extend([format!("{:x}\r\n", chunk.len()).as_bytes(), chunk, b"\r\n"].concat());
            }
            response.extend(b"0\r\n\r\n");
        } else {
            response.extend(&body);
        }
        if matches!(answer, Answer::BreakOff | Answer::Stall) {
            response.truncate(start + (response.len() - start) / 2);
        }
        stream.write_all(&response).await.ok()?;
        match answer {
            Answer::BreakOff | Answer::Last => return None,
            Answer::Stall => {
                let _ = stream.read_u8().await;
                return None;
            }
            _ => {}
        }
    }
}
