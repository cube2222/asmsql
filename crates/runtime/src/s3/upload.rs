//! Writes objects in parts, which can be uploaded at the same time. The object only appears once all of them are there. See
//! [the overview](https://docs.aws.amazon.com/AmazonS3/latest/userguide/mpuoverview.html).
//!
//! Parts of an upload that's never finished stay, and cost money, although nobody sees them. So it has to be cancelled if something fails, also if the process ends.

use super::bucket::{Bucket, Change, Refused, escape, field};
use bytes::Bytes;
use futures_util::future::join_all;
use http::{Method, header::ETAG};
use std::{
    fmt::Write,
    io,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{runtime::Handle, sync::Semaphore, time::timeout};

/// How long cancelling may take, for example if the network is gone.
const TIME_TO_CANCEL: Duration = Duration::from_secs(3);

/// How large a part has to be, given the size of the first one, which needs at least 5 MB. S3 allows 10,000 parts, and nobody knows how many there will be, so later ones are
/// larger. The first 2,000 have the same size, because some servers want that for all of them. With 8 MB, these have 16 GB, and all parts together 5 TB.
pub fn part_size(number: usize, first: usize) -> usize {
    first * (1 + number.saturating_sub(1950) / 50)
}

pub struct Upload {
    bucket: Arc<Bucket>,
    key: String,
    id: String,
    /// Nobody ever gets a permit, but it's closed once this is finished or cancelled, and that ends all waiting.
    over: Semaphore,
}

/// Those that aren't finished, with what can send requests for them.
static UNFINISHED: Mutex<Vec<(Handle, Weak<Upload>)>> = Mutex::new(vec![]);

/// Cancels everything that isn't finished, for when the process ends right away.
pub fn cancel_unfinished() {
    let all = std::mem::take(&mut *UNFINISHED.lock().unwrap());
    let (ios, uploads): (Vec<Handle>, Vec<Arc<Upload>>) = all.into_iter().filter_map(|(io, upload)| Some((io, upload.upgrade()?))).unzip();
    // Nearly always, it's the same for all of them.
    if let Some(io) = ios.first() {
        cancel(io, &uploads);
    }
}

/// Waits until these are cancelled. If that doesn't work, there's nothing else to do.
pub fn cancel(io: &Handle, uploads: &[Arc<Upload>]) {
    let _ = io.block_on(async { timeout(TIME_TO_CANCEL, join_all(uploads.iter().map(|upload| upload.cancel()))).await });
}

impl Upload {
    pub async fn start(bucket: Arc<Bucket>, key: String) -> io::Result<Arc<Upload>> {
        let (_, answer) = bucket.change(&Change { method: Method::POST, key: &key, query: "uploads=", body: Bytes::new() }).await?;
        let id = field(&String::from_utf8_lossy(&answer), "UploadId").map(String::from);
        let id = id.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the server doesn't support uploads in parts"))?;
        let upload = Arc::new(Upload { bucket, key, id, over: Semaphore::new(0) });
        let mut all = UNFINISHED.lock().unwrap();
        all.retain(|(_, upload)| upload.strong_count() > 0);
        all.push((Handle::current(), Arc::downgrade(&upload)));
        Ok(upload)
    }

    /// Uploads a part. All but the last one need [enough](part_size) bytes. Returns what identifies it. If the upload is cancelled, this never returns.
    pub async fn part(&self, number: usize, body: Bytes) -> io::Result<String> {
        let query = format!("partNumber={}&uploadId={}", number + 1, escape(&self.id));
        let change = Change { method: Method::PUT, key: &self.key, query: &query, body };
        let (headers, _) = self.unless_cancelled(self.bucket.change(&change)).await?;
        let etag = headers.get(ETAG).and_then(|etag| etag.to_str().ok());
        etag.map(String::from).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the server doesn't say what identifies a part"))
    }

    /// Makes an object of all parts, which have so many bytes together.
    pub async fn finish(&self, parts: &[String], size: usize) -> io::Result<()> {
        let mut body = String::from("<CompleteMultipartUpload>");
        for (number, etag) in parts.iter().enumerate() {
            write!(body, "<Part><PartNumber>{}</PartNumber><ETag>{etag}</ETag></Part>", number + 1).expect("strings can have any length");
        }
        body += "</CompleteMultipartUpload>";
        let query = format!("uploadId={}", escape(&self.id));
        let change = Change { method: Method::POST, key: &self.key, query: &query, body: body.into() };
        let finished = self.unless_cancelled(self.bucket.change(&change)).await;
        if let Err(error) = finished
            && !(is_unknown(&error) && self.is_there(parts.len(), size).await.unwrap_or(false))
        {
            return Err(error);
        }
        self.over.close();
        Ok(())
    }

    /// Stops something once the upload is cancelled. Whoever waits for it is stopped as well, or the process is about to end, and then an error could end it too early.
    async fn unless_cancelled<T>(&self, work: impl Future<Output = T>) -> T {
        tokio::select! {
            done = work => done,
            _ = self.over.acquire() => std::future::pending().await,
        }
    }

    /// If the answer got lost, the request is repeated, and S3 may not know the upload anymore because it's finished. So this looks at the object. The ETag of one that was
    /// uploaded in parts ends with their number.
    async fn is_there(&self, parts: usize, size: usize) -> io::Result<bool> {
        let (end, etag) = self.bucket.read_end(&self.key, None, 1).await?;
        Ok(end.size == size as u64 && etag.trim_matches('"').ends_with(&format!("-{parts}")))
    }

    /// Removes all parts. Those that are still on their way stop first. They would stay if they arrived later, and until then, they would use the network.
    async fn cancel(&self) {
        if !self.over.is_closed() {
            self.over.close();
            let query = format!("uploadId={}", escape(&self.id));
            let _ = self.bucket.change(&Change { method: Method::DELETE, key: &self.key, query: &query, body: Bytes::new() }).await;
        }
    }
}

/// Whether S3 doesn't know an upload.
fn is_unknown(error: &io::Error) -> bool {
    error.get_ref().and_then(|error| error.downcast_ref::<Refused>()).is_some_and(|refused| refused.code == "NoSuchUpload")
}

/// Uploads a whole object at once.
pub async fn put(bucket: &Bucket, key: &str, body: Bytes) -> io::Result<()> {
    bucket.change(&Change { method: Method::PUT, key, query: "", body }).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_of_parts() {
        assert_eq!([0, 1999, 2000, 2049, 2050, 9999].map(|number| part_size(number, 8 << 20) >> 20), [8, 8, 16, 16, 24, 1288]);
        let all: usize = (0..10_000).map(|number| part_size(number, 8 << 20)).sum();
        assert_eq!(all >> 40, 4);
    }
}
