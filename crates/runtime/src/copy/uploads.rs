//! Files on S3, for `COPY ... TO 's3://...'`.
//!
//! ```text
//! bytes of a file → parts of 8 MB → uploaded by the threads for IO, several at once → the file appears once all parts are there
//! ```
//!
//! With partitions, no file appears before all parts of all files are there. Files that are too small for a part are only uploaded after that, and stay in memory until then.
//! So if something fails, there's nothing to see, unless that happens while the files appear.

use super::{CopyOptions, Files, partitions::Partitions};
use crate::{
    Error, Result,
    s3::{Bucket, S3, Upload, cancel, has_any, part_size, put},
    web::pace::at_once,
    schedule::Cancel,
};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use std::{
    io,
    mem::take,
    sync::{Arc, Mutex},
};
use tokio::{runtime::Handle, sync::Semaphore, task::JoinHandle};

/// How many files appear at the same time, at most. The bucket has a limit for requests as well.
const FILES_AT_ONCE: usize = 1024;

/// What it takes to write to S3.
pub struct Remote<'a> {
    pub s3: &'a S3,
    pub io: &'a Handle,
    pub cancel: &'a Cancel,
}

/// Waits for requests, unless the query is cancelled.
struct Waiting {
    io: Handle,
    cancel: Cancel,
}

pub struct Uploads {
    waiting: Waiting,
    /// As it was written.
    name: String,
    bucket: Arc<Bucket>,
    /// The key of the file. If it's a folder, that's what all of them start with, and these have an ending, too.
    key: String,
    ending: Option<&'static str>,
    /// By their numbers.
    files: Vec<Option<RemoteFile>>,
    /// How large the first parts are.
    part: usize,
    /// How many bytes are in memory because they aren't enough for a part, or were kept for one.
    kept: usize,
    /// How much memory was needed so far, at most.
    needed: usize,
    sending: Arc<Sending>,
    is_finished: bool,
}

/// A file that's being written.
struct RemoteFile {
    key: String,
    /// What comes after the last part.
    rest: Vec<u8>,
    size: usize,
    /// Without one, there's no part yet.
    upload: Option<Arc<Upload>>,
    /// Each returns what identifies it, unless it failed.
    parts: Vec<JoinHandle<Option<String>>>,
}

/// All parts that are on their way.
struct Sending {
    /// For so many bytes. A part takes what it has, or everything if it's larger.
    room: Semaphore,
    bytes: usize,
    /// Why the first one failed.
    failed: Mutex<Option<io::Error>>,
}

impl Sending {
    fn new(bytes: usize) -> Arc<Self> {
        Arc::new(Sending { room: Semaphore::new(bytes), bytes, failed: Mutex::new(None) })
    }

    fn check(&self) -> io::Result<()> {
        self.failed.lock().unwrap().take().map_or(Ok(()), Err)
    }
}

impl Uploads {
    /// Fails right away if nothing can be written there. With an ending, it's a folder, which has to be empty unless it `overwrites`. If possible, parts that are on their way
    /// only take so much memory.
    pub fn new(name: &str, folder: Option<(&'static str, bool)>, options: &CopyOptions, memory: usize, Remote { s3, io, cancel }: Remote) -> Result<Self> {
        let error = |source| Error::Io { name: name.into(), source };
        let waiting = Waiting { io: io.clone(), cancel: cancel.clone() };
        let (bucket, key) = waiting.wait(s3.place(name))?;
        let mut key = key.to_string();
        if let Some((_, overwrites)) = folder {
            key.truncate(key.trim_end_matches('/').len());
            key += if key.is_empty() { "" } else { "/" };
            if !overwrites && waiting.wait(async { has_any(&bucket, &key).await.map_err(error) })? {
                return Err(Error::NotEmpty(name.into()));
            }
        } else if key.is_empty() || key.ends_with('/') {
            return Err(error(io::ErrorKind::IsADirectory.into()));
        }
        // As many as the bucket has requests for at the same time, and some that wait.
        let bytes = ((at_once(options.part) + 2) * options.part).min(memory).max(options.part);
        let sending = Sending::new(bytes);
        let ending = folder.map(|(ending, _)| ending);
        let mut uploads = Uploads { waiting, name: name.into(), bucket, key, ending, files: vec![], part: options.part, kept: 0, needed: 0, sending, is_finished: false };
        uploads.start()?;
        Ok(uploads)
    }

    fn error(&self, source: io::Error) -> Error {
        Error::Io { name: self.name.clone(), source }
    }

    /// The upload of a single file starts before there's anything to write, because that shows whether it's possible.
    fn start(&mut self) -> Result<()> {
        if self.ending.is_none() {
            let upload = self.start_upload(self.key.clone())?;
            self.files = vec![Some(RemoteFile { upload: Some(upload), ..RemoteFile::new(self.key.clone()) })];
        }
        Ok(())
    }

    fn start_upload(&self, key: String) -> Result<Arc<Upload>> {
        self.waiting.wait(async { Upload::start(self.bucket.clone(), key).await.map_err(|source| self.error(source)) })
    }

    /// Uploads what a file has after its last part. This waits if too much is on its way already.
    fn send(&mut self, number: usize) -> Result<()> {
        let file = self.files[number].as_ref().expect("it has something to send");
        let upload = match &file.upload {
            Some(upload) => upload.clone(),
            None => self.start_upload(file.key.clone())?,
        };
        // From here on, it's cancelled if anything fails.
        let file = self.files[number].as_mut().expect("it's still there");
        file.upload = Some(upload.clone());
        self.kept -= file.rest.capacity();
        let (body, part) = (Bytes::from(take(&mut file.rest)), file.parts.len());
        self.needed = self.needed.max(self.kept + self.sending.bytes.max(body.len()));
        let (sending, permits) = (self.sending.clone(), body.len().min(self.sending.bytes));
        self.waiting.wait(async {
            sending.room.acquire_many(permits as u32).await.expect("it's never closed").forget();
            Ok(())
        })?;
        let uploaded = self.waiting.io.spawn(async move {
            let uploaded = upload.part(part, body).await;
            sending.room.add_permits(permits);
            uploaded.map_err(|error| _ = sending.failed.lock().unwrap().get_or_insert(error)).ok()
        });
        self.files[number].as_mut().expect("it's still there").parts.push(uploaded);
        Ok(())
    }

    /// Removes everything that was uploaded so far.
    fn undo(&mut self) {
        let mut uploads = vec![];
        for file in take(&mut self.files).into_iter().flatten() {
            file.parts.iter().for_each(|part| part.abort());
            uploads.extend(file.upload);
        }
        cancel(&self.waiting.io, &uploads);
        self.sending = Sending::new(self.sending.bytes);
        self.kept = 0;
    }

    /// Waits until all parts are there, and then makes all files appear.
    async fn finish_all(&mut self) -> io::Result<()> {
        let mut ready = vec![];
        for file in self.files.iter_mut().flatten() {
            let mut parts = vec![];
            for part in &mut file.parts {
                let Some(uploaded) = part.await.expect("uploading doesn't panic") else {
                    self.sending.check()?;
                    return Err(io::Error::other("a part of the file couldn't be uploaded"));
                };
                parts.push(uploaded);
            }
            ready.push((&file.key, Bytes::from(take(&mut file.rest)), file.size, &file.upload, parts));
        }
        let bucket = &self.bucket;
        let appear = ready.into_iter().map(|(key, rest, size, upload, parts)| async move {
            match upload {
                Some(upload) => upload.finish(&parts, size).await,
                None => put(bucket, key, rest).await,
            }
        });
        stream::iter(appear).buffer_unordered(FILES_AT_ONCE).try_collect().await
    }
}

impl RemoteFile {
    fn new(key: String) -> Self {
        RemoteFile { key, rest: vec![], size: 0, upload: None, parts: vec![] }
    }
}

impl Waiting {
    fn wait<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        self.io.block_on(async {
            tokio::select! {
                done = work => done,
                () = self.cancel.cancelled() => Err(Error::Cancelled),
            }
        })
    }
}

impl Files for Uploads {
    fn write(&mut self, number: usize, mut bytes: &[u8], partitions: &Partitions) -> Result<()> {
        self.sending.check().map_err(|error| self.error(error))?;
        if self.files.len() <= number {
            self.files.resize_with(number + 1, || None);
        }
        if self.files[number].is_none() {
            let ending = self.ending.expect("a single file is always there");
            let folder = String::from_utf8(partitions.folder(number)).expect("other bytes are escaped");
            self.files[number] = Some(RemoteFile::new(format!("{}{folder}/data_0.{ending}", self.key)));
        }
        while !bytes.is_empty() {
            let file = self.files[number].as_mut().expect("it was there, or is new");
            let (size, before) = (part_size(file.parts.len(), self.part), file.rest.capacity());
            if !file.parts.is_empty() {
                // There will probably be another whole one.
                file.rest.reserve_exact(size - file.rest.len());
            }
            let now = bytes.len().min(size - file.rest.len());
            file.rest.extend_from_slice(&bytes[..now]);
            file.size += now;
            self.kept += file.rest.capacity() - before;
            bytes = &bytes[now..];
            if file.rest.len() == size {
                self.send(number)?;
            }
        }
        self.needed = self.needed.max(self.kept);
        Ok(())
    }

    fn needed(&self) -> usize {
        self.needed
    }

    fn can_start_again(&self) -> bool {
        true
    }

    fn start_again(&mut self) -> Result<()> {
        if self.files.iter().flatten().all(|file| file.size == 0) {
            return Ok(());
        }
        self.undo();
        self.start()
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        for number in 0..self.files.len() {
            // The last part can have any size, and a file without anything needs one as well.
            if self.files[number].as_ref().is_some_and(|file| file.upload.is_some() && (!file.rest.is_empty() || file.parts.is_empty())) {
                self.send(number)?;
            }
        }
        let Waiting { io, cancel } = &self.waiting;
        let (io, cancel) = (io.clone(), cancel.clone());
        let finished = io.block_on(async {
            tokio::select! {
                done = self.finish_all() => Some(done),
                () = cancel.cancelled() => None,
            }
        });
        finished.ok_or(Error::Cancelled)?.map_err(|error| self.error(error))?;
        self.is_finished = true;
        Ok(())
    }
}

impl Drop for Uploads {
    fn drop(&mut self) {
        if !self.is_finished {
            self.undo();
        }
    }
}
