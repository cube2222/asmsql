//! Files on S3, or on a server that works like it.

mod account;
mod bucket;
mod connections;
mod http;
mod list;
mod pace;
mod requests;
pub mod search;
mod upload;

use crate::{
    Error, Result,
    storage::{BoxFuture, End, Storage, USUAL_FOOTER},
};
use account::Account;
use futures_util::future::try_join_all;
use search::Search;
use std::{
    collections::HashMap,
    io,
    ops::Range,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::Mutex;

pub use bucket::Bucket;
pub use pace::at_once;
pub use upload::{Upload, cancel, cancel_unfinished, part_size, put};

/// How to reach S3. What isn't set here comes from the environment and `~/.aws`, as for AWS's own tools.
#[derive(Clone)]
pub struct S3Options {
    /// The URL of another server than Amazon's.
    pub endpoint: Option<String>,
    /// Where buckets probably are. If one is somewhere else, S3 says where, and that takes a bit longer.
    pub region: Option<String>,
    /// Whether to sign requests if there are credentials.
    pub sign: bool,
    /// How long to wait for the next bytes of a response before trying again.
    pub patience: Duration,
}

impl Default for S3Options {
    fn default() -> Self {
        S3Options { endpoint: None, region: None, sign: std::env::var_os("AWS_SKIP_SIGNATURE").is_none(), patience: Duration::from_secs(5) }
    }
}

/// Files up to this size are read at once when they are opened.
const SMALL: usize = 512 << 10;

pub struct S3 {
    account: Arc<Account>,
    buckets: Mutex<HashMap<String, Arc<Bucket>>>,
}

impl S3 {
    pub fn new(options: S3Options) -> Self {
        S3 { account: Arc::new(Account::new(options)), buckets: Default::default() }
    }

    /// Searches for all files that match a URL such as `s3://bucket/path/*.parquet`.
    pub async fn search(&self, url: &str) -> Result<Search> {
        let (bucket, key) = self.place(url).await?;
        Search::new(url, bucket, key)
    }

    /// The bucket of a URL, and what comes after it.
    pub async fn place<'a>(&self, url: &'a str) -> Result<(Arc<Bucket>, &'a str)> {
        let (name, key) = url.strip_prefix("s3://").and_then(|path| path.split_once('/')).ok_or_else(|| invalid(url))?;
        let bucket = self.bucket(name).await.map_err(|source| Error::Io { name: url.into(), source })?;
        Ok((bucket, key))
    }

    async fn bucket(&self, name: &str) -> io::Result<Arc<Bucket>> {
        let mut buckets = self.buckets.lock().await;
        if let Some(bucket) = buckets.get(name) {
            return Ok(bucket.clone());
        }
        let bucket = Arc::new(Bucket::open(name, self.account.clone()).await?);
        buckets.insert(name.into(), bucket.clone());
        Ok(bucket)
    }
}

fn invalid(url: &str) -> Error {
    Error::Io { name: url.into(), source: io::Error::new(io::ErrorKind::InvalidInput, "it should look like `s3://bucket/path/*.parquet`") }
}

/// Whether there's any object whose key starts like this.
pub async fn has_any(bucket: &Bucket, prefix: &str) -> io::Result<bool> {
    // Signatures need the names in order.
    let page = bucket.list(&[("list-type", "2"), ("max-keys", "1"), ("prefix", prefix)]).await?;
    Ok(String::from_utf8_lossy(&page).contains("<Key>"))
}

struct S3File(Arc<Object>);

struct Object {
    bucket: Arc<Bucket>,
    key: String,
    /// `None` if we only have its name.
    size: Option<u64>,
    /// The version of the file. It's known once a part of the file was read, and all others have to
    /// come from the same version.
    etag: OnceLock<String>,
}

impl Storage for S3File {
    fn name(&self) -> String {
        format!("s3://{}/{}", self.0.bucket.name, self.0.key)
    }

    fn version(&self) -> Vec<u8> {
        self.0.etag.get().map_or(vec![], |etag| etag.clone().into())
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn is_read_at_once(&self) -> bool {
        self.0.size.is_some_and(|size| size as usize <= SMALL)
    }

    fn first_read(&self) -> usize {
        match self.0.size.map(|size| size as usize) {
            Some(size) if size <= SMALL => size,
            // Larger files often have a larger footer, and this is only a small part of the file.
            Some(size) => (size / 1000).clamp(USUAL_FOOTER, SMALL),
            // It's a single file, so what matters is to need only one request.
            None => SMALL,
        }
    }

    fn size(&self) -> BoxFuture<io::Result<u64>> {
        if let Some(size) = self.0.size {
            return Box::pin(async move { Ok(size) });
        }
        // This also finds out the version of the file. It's not possible to ask for no bytes.
        let end = self.read_end(1);
        Box::pin(async { Ok(end.await?.size) })
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let object = self.0.clone();
        Box::pin(async move {
            let (end, etag) = object.bucket.read_end(&object.key, object.etag.get().map(|etag| &etag[..]), len).await?;
            object.etag.get_or_init(|| etag);
            Ok(end)
        })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let object = self.0.clone();
        Box::pin(async move {
            let etag = object.etag.get().expect("the end is read first");
            let buffers = ranges.iter_mut().map(|(range, buffer)| (range.start, &mut buffer[..(range.end - range.start) as usize]));
            try_join_all(requests::plan(buffers).into_iter().map(|part| object.bucket.read(&object.key, etag, part))).await?;
            Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect())
        })
    }
}
