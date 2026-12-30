//! Requests to one bucket. They are tried again if they fail or hang.

use super::account::Account;
use crate::{
    storage::End,
    web::{Answer, Failure, SMALL_BODY, Retries, Traffic, connections::Connections, messages::Length, pace::Limit, permanent, requests::Part},
};
use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode, Uri};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use std::{
    error, fmt, io,
    ops::Range,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;

/// How often to believe that a bucket is somewhere else. Once is usual.
const MOST_REGIONS: usize = 5;

/// More than a page of a listing can have: a thousand keys with a thousand characters, each of them escaped.
const LARGEST_PAGE: usize = 32 << 20;

/// What has to be escaped in the query of a URL, and in its path.
const IN_QUERY: AsciiSet = NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
const IN_PATH: AsciiSet = IN_QUERY.remove(b'/');

pub struct Bucket {
    pub name: String,
    account: Arc<Account>,
    /// `None` for Amazon's own servers.
    endpoint: Option<String>,
    site: Mutex<Arc<Site>>,
    traffic: Traffic,
    /// Limits how many listings run at once. They don't wait for all the files that were found already.
    listing: Semaphore,
}

/// Where a bucket is.
struct Site {
    region: String,
    /// The URL that keys are appended to.
    url: String,
    connections: Arc<Connections>,
}

/// A request that changes something. It can be repeated.
pub struct Change<'a> {
    pub method: Method,
    pub key: &'a str,
    /// What comes after the question mark. The values have to be [escaped](escape).
    pub query: &'a str,
    pub body: Bytes,
}

/// What S3 says about a request that it didn't answer.
#[derive(Debug)]
pub struct Refused {
    /// Such as `NoSuchKey`, if there's one.
    pub code: String,
    message: String,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl error::Error for Refused {}

impl Bucket {
    pub async fn open(name: &str, account: Arc<Account>) -> io::Result<Self> {
        let endpoint = account.endpoint().await.map_err(io::Error::other)?;
        let region = account.region().await.map_err(io::Error::other)?;
        let site = Mutex::new(Arc::new(Site::new(name, endpoint.as_deref(), &region, account.options.patience)?));
        let traffic = Traffic::new(Limit::new(), account.options.patience);
        Ok(Bucket { name: name.into(), account, endpoint, site, traffic, listing: Semaphore::new(64) })
    }

    /// Reads the last `len` bytes of an object, or all of it if it's shorter. Also returns its ETag, which
    /// identifies this version of it.
    pub async fn read_end(&self, key: &str, etag: Option<&str>, len: usize) -> io::Result<(End, String)> {
        let _permit = self.traffic.permit(len).await;
        let mut retries = Retries::default();
        loop {
            match self.try_read_end(key, etag, len).await {
                Ok(end) => return Ok(end),
                Err(failure) => retries.after(failure).await?,
            }
        }
    }

    async fn try_read_end(&self, key: &str, etag: Option<&str>, len: usize) -> Result<(End, String), Failure> {
        let mut answer = self.get(&escape_path(key), &[("range", Some(&format!("bytes=-{len}"))), ("if-match", etag)]).await?;
        // Such as "bytes 100-199/200".
        let size = answer.header("content-range").and_then(|range| range.rsplit('/').next()?.parse().ok());
        let size: u64 = size.ok_or_else(|| permanent("the server doesn't support reading parts of a file"))?;
        if *answer.response.body() != Length::Known(size.min(len as u64) as usize) {
            // Probably an error that somebody on the way has made of it.
            return Err(Failure { error: io::Error::other("the server returned something else than the end of the file"), temporary: true, overloaded: true });
        }
        let etag = answer.header("etag").unwrap_or_default().to_string();
        let bytes = answer.body(len).await;
        Ok((End { size, bytes: self.traffic.finish(answer, bytes)?.into() }, etag))
    }

    /// Reads a part of an object. If it fails in the middle, it continues from there.
    pub async fn read(&self, key: &str, etag: &str, mut part: Part<'_>) -> io::Result<()> {
        let _permit = self.traffic.permit((part.range.end - part.range.start) as usize).await;
        let path = escape_path(key);
        let mut retries = Retries::default();
        loop {
            let start = part.range.start;
            match self.try_read(&path, etag, &mut part).await {
                Ok(()) => return Ok(()),
                Err(failure) => retries.after(failure).await?,
            }
            if part.range.start > start {
                retries = Retries::default();
            }
        }
    }

    async fn try_read(&self, path: &str, etag: &str, part: &mut Part<'_>) -> Result<(), Failure> {
        let Range { start, end } = part.range;
        let range = format!("bytes={start}-{}", end - 1);
        let mut answer = self.get(path, &[("range", Some(&range)), ("if-match", Some(etag))]).await?;
        if *answer.response.body() != Length::Known((end - start) as usize) {
            return Err(permanent("the server returned another range than the requested one"));
        }
        let received = part.fill(&mut answer.connection).await;
        self.traffic.finish(answer, received)
    }

    /// Requests a page of a listing.
    pub async fn list(&self, query: &[(&str, &str)]) -> io::Result<Vec<u8>> {
        let _permit = self.listing.acquire().await.expect("it's never closed");
        let query: Vec<String> = query.iter().map(|(name, value)| format!("{name}={}", escape(value))).collect();
        let target = format!("?{}", query.join("&"));
        let mut retries = Retries::default();
        loop {
            match self.try_list(&target).await {
                Ok(page) => return Ok(page),
                Err(failure) => retries.after(failure).await?,
            }
        }
    }

    async fn try_list(&self, target: &str) -> Result<Vec<u8>, Failure> {
        let mut answer = self.get(target, &[]).await?;
        let page = answer.body(LARGEST_PAGE).await;
        self.traffic.finish(answer, page)
    }

    /// Changes something. Returns the headers and the body of the answer.
    pub async fn change(&self, change: &Change<'_>) -> io::Result<(HeaderMap, Vec<u8>)> {
        let _permit = self.traffic.permit(change.body.len()).await;
        let mut target = escape_path(change.key);
        if !change.query.is_empty() {
            target = format!("{target}?{}", change.query);
        }
        let mut retries = Retries::default();
        loop {
            match self.try_change(&target, change).await {
                Ok(answer) => return Ok(answer),
                Err(failure) => retries.after(failure).await?,
            }
        }
    }

    async fn try_change(&self, target: &str, change: &Change<'_>) -> Result<(HeaderMap, Vec<u8>), Failure> {
        let mut answer = self.send(&change.method, target, &[], &change.body).await?;
        let body = answer.body(SMALL_BODY).await;
        let headers = answer.response.headers().clone();
        let body = self.traffic.finish(answer, body)?;
        let text = String::from_utf8_lossy(&body);
        // S3 can start its answer before it's done, and something can still go wrong then.
        if text.contains("<Error>") {
            return Err(Failure { error: io::Error::other(refused(StatusCode::OK, &text)), temporary: true, overloaded: true });
        }
        Ok((headers, body))
    }

    fn site(&self) -> Arc<Site> {
        self.site.lock().unwrap().clone()
    }

    /// Sends a request, and returns once a successful response starts.
    async fn get(&self, target: &str, headers: &[(&str, Option<&str>)]) -> Result<Answer, Failure> {
        self.send(&Method::GET, target, headers, &Bytes::new()).await
    }

    async fn send(&self, method: &Method, target: &str, headers: &[(&str, Option<&str>)], body: &Bytes) -> Result<Answer, Failure> {
        for _ in 0..MOST_REGIONS {
            let site = self.site();
            let mut request = Request::builder().method(method).uri(format!("{}{target}", site.url));
            for (name, value) in headers {
                if let Some(value) = value {
                    request = request.header(*name, *value);
                }
            }
            let (mut head, body) = request.body(body.clone()).map_err(permanent)?.into_parts();
            let signed = self.account.sign(&mut head, &site.region).await.map_err(permanent)?;
            let request = Request::from_parts(head, body);
            // The time for a change depends on its size, and sending it twice would only take longer.
            let mut answer = self.traffic.send(&site.connections, &request, method == Method::GET).await?;
            if answer.response.status().is_success() {
                return Ok(answer);
            }
            if let Some(region) = answer.header("x-amz-bucket-region").filter(|region| *region != site.region) {
                *self.site.lock().unwrap() = Arc::new(Site::new(&self.name, self.endpoint.as_deref(), region, self.account.options.patience)?);
                continue;
            }
            let status = answer.response.status();
            let mut refused = refused(status, &String::from_utf8_lossy(&answer.body(SMALL_BODY).await?));
            if status == StatusCode::FORBIDDEN && !signed {
                refused.message += " (the request wasn't signed, because no credentials were found)";
            }
            let temporary = status.is_server_error() || [StatusCode::TOO_MANY_REQUESTS, StatusCode::REQUEST_TIMEOUT].contains(&status);
            return Err(Failure { error: io::Error::other(refused), temporary, overloaded: true });
        }
        Err(permanent("the server says again and again that the bucket is in another region"))
    }
}

impl Site {
    fn new(bucket: &str, endpoint: Option<&str>, region: &str, patience: Duration) -> io::Result<Self> {
        let url = match endpoint {
            Some(endpoint) => format!("{}/{bucket}/", endpoint.trim_end_matches('/')),
            // The certificate is only valid for a single name before the rest.
            None if bucket.contains('.') => format!("https://s3.{region}.amazonaws.com/{bucket}/"),
            None => format!("https://{bucket}.s3.{region}.amazonaws.com/"),
        };
        let connections = url.parse::<Uri>().ok().and_then(|url| Connections::new(&url, patience));
        let connections = connections.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid URL `{url}`")))?;
        Ok(Site { region: region.into(), url, connections: Arc::new(connections) })
    }
}

fn escape_path(key: &str) -> String {
    utf8_percent_encode(key, &IN_PATH).to_string()
}

/// For a value in the query of a URL.
pub fn escape(value: &str) -> String {
    utf8_percent_encode(value, &IN_QUERY).to_string()
}

/// A part of an answer, such as the `Code` of `<Error><Code>AccessDenied</Code><Message>Access Denied</Message>...`.
pub fn field<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    xml.split_once(&format!("<{name}>"))?.1.split_once("</").map(|(text, _)| text)
}

fn refused(status: StatusCode, body: &str) -> Refused {
    let [code, message] = ["Code", "Message"].map(|name| field(body, name));
    let message = match [code, message].into_iter().flatten().collect::<Vec<_>>().join(": ") {
        _ if status == StatusCode::PRECONDITION_FAILED => "the file was replaced while reading it".into(),
        nothing if nothing.is_empty() => format!("HTTP status {status}"),
        message => message,
    };
    Refused { code: code.unwrap_or_default().into(), message }
}
