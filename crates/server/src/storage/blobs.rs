//! Where stored objects live: S3-compatible object storage, which is
//! SeaweedFS on the local stack and Hetzner Object Storage in production,
//! or memory in tests. Only the plainest S3 calls are used, since SeaweedFS
//! has little else (docs/adr/0004).

use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::{StreamExt, TryStreamExt};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload, RetryConfig};
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Why the object storage failed.
#[derive(Debug)]
pub struct BlobError(pub String);

impl fmt::Display for BlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "object storage: {}", self.0)
    }
}

impl std::error::Error for BlobError {}

impl From<object_store::Error> for BlobError {
    fn from(error: object_store::Error) -> Self {
        Self(error.to_string())
    }
}

/// Where stored objects live.
pub trait Blobs: Send + Sync {
    /// The object's size in bytes, or nothing if there is no such object.
    fn size<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<u64>, BlobError>>;

    /// Stores an object, replacing any of that name.
    fn put<'a>(&'a self, name: &'a str, bytes: Bytes) -> BoxFuture<'a, Result<(), BlobError>>;

    /// The bytes in `range` of an object, which must be within it.
    fn read<'a>(
        &'a self,
        name: &'a str,
        range: Range<u64>,
    ) -> BoxFuture<'a, Result<Bytes, BlobError>>;

    /// The names of up to `limit` objects under `prefix`, which ends in `/`.
    fn list<'a>(
        &'a self,
        prefix: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<String>, BlobError>>;

    /// Deletes an object. One already gone is deleted. A try that fails may be followed by another,
    /// and may itself land after that, so this is only for a name nothing is stored under again.
    fn delete<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>>;

    /// Deletes an object as [`Blobs::delete`] does, but asks only once. So once this succeeds, no
    /// delete it sent can land later. If it fails, one may.
    fn delete_once<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>>;
}

/// Where an S3-compatible store is, and the bucket the server uses.
#[derive(Clone, PartialEq, Eq)]
pub struct S3Settings {
    /// Such as `https://fsn1.your-objectstorage.com`.
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
}

/// Never shows the secret key.
impl fmt::Debug for S3Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Settings")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key", &self.access_key)
            .field("secret_key", &"[secret]")
            .finish()
    }
}

impl S3Settings {
    /// The local stack's SeaweedFS, set up by `bin/dev`.
    pub fn local() -> Self {
        Self {
            endpoint: "http://127.0.0.1:8333".into(),
            region: "us-east-1".into(),
            bucket: "posthouse".into(),
            access_key: "posthouse".into(),
            secret_key: "posthouse-local-only".into(),
        }
    }
}

/// An S3-compatible store, addressed by path, as SeaweedFS needs.
pub struct S3 {
    store: AmazonS3,
    /// The same store, for what mustn't be tried again by the client itself.
    once: AmazonS3,
}

impl S3 {
    pub fn new(settings: &S3Settings) -> Result<Self, BlobError> {
        let plain_http = url::Url::parse(&settings.endpoint)
            .map_err(|error| BlobError(format!("the endpoint isn't a URL: {error}")))?
            .scheme()
            == "http";
        let builder = AmazonS3Builder::new()
            .with_endpoint(&settings.endpoint)
            .with_region(&settings.region)
            .with_bucket_name(&settings.bucket)
            .with_access_key_id(&settings.access_key)
            .with_secret_access_key(&settings.secret_key)
            .with_allow_http(plain_http)
            .with_virtual_hosted_style_request(false);
        let no_retries = RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        };
        Ok(Self {
            store: builder.clone().build()?,
            once: builder.with_retry(no_retries).build()?,
        })
    }
}

impl Blobs for S3 {
    fn size<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<u64>, BlobError>> {
        Box::pin(async move {
            match self.store.head(&Path::from(name)).await {
                Ok(meta) => Ok(Some(meta.size)),
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
    }

    fn put<'a>(&'a self, name: &'a str, bytes: Bytes) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(async move {
            self.store
                .put(&Path::from(name), PutPayload::from_bytes(bytes))
                .await?;
            Ok(())
        })
    }

    fn read<'a>(
        &'a self,
        name: &'a str,
        range: Range<u64>,
    ) -> BoxFuture<'a, Result<Bytes, BlobError>> {
        Box::pin(async move { Ok(self.store.get_range(&Path::from(name), range).await?) })
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<String>, BlobError>> {
        Box::pin(async move {
            let prefix = Path::from(prefix.trim_end_matches('/'));
            let names = self
                .store
                .list(Some(&prefix))
                .take(limit)
                .map_ok(|meta| meta.location.to_string())
                .try_collect()
                .await?;
            Ok(names)
        })
    }

    fn delete<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(delete_from(&self.store, name))
    }

    fn delete_once<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        Box::pin(delete_from(&self.once, name))
    }
}

async fn delete_from(store: &AmazonS3, name: &str) -> Result<(), BlobError> {
    match store.delete(&Path::from(name)).await {
        Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Objects in memory, for tests. It counts the bytes read from it, so a
/// test can tell how much of an object a download read.
#[derive(Default)]
pub struct Memory {
    objects: Mutex<BTreeMap<String, Bytes>>,
    read: AtomicU64,
    reads: AtomicU64,
    puts: AtomicU64,
    refusing_deletes: AtomicBool,
    refusing_puts: AtomicBool,
}

impl Memory {
    /// Every object's name and bytes.
    pub fn objects(&self) -> BTreeMap<String, Bytes> {
        self.objects.lock().unwrap().clone()
    }

    /// How many bytes have been read, by [`Blobs::read`].
    pub fn bytes_read(&self) -> u64 {
        self.read.load(Ordering::Relaxed)
    }

    /// How many times [`Blobs::read`] was called for them.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// Makes every delete fail, as an outage would, or work again.
    pub fn refuse_deletes(&self, refuse: bool) {
        self.refusing_deletes.store(refuse, Ordering::Relaxed);
    }

    /// Makes every put fail, as an outage would, or work again.
    pub fn refuse_puts(&self, refuse: bool) {
        self.refusing_puts.store(refuse, Ordering::Relaxed);
    }

    /// How many objects have been stored, by [`Blobs::put`].
    pub fn puts(&self) -> u64 {
        self.puts.load(Ordering::Relaxed)
    }
}

impl Blobs for Memory {
    fn size<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<u64>, BlobError>> {
        let size = self
            .objects
            .lock()
            .unwrap()
            .get(name)
            .map(|bytes| bytes.len() as u64);
        Box::pin(async move { Ok(size) })
    }

    fn put<'a>(&'a self, name: &'a str, bytes: Bytes) -> BoxFuture<'a, Result<(), BlobError>> {
        if self.refusing_puts.load(Ordering::Relaxed) {
            return Box::pin(async { Err(BlobError("puts are refused".into())) });
        }
        self.puts.fetch_add(1, Ordering::Relaxed);
        self.objects.lock().unwrap().insert(name.to_owned(), bytes);
        Box::pin(async { Ok(()) })
    }

    fn read<'a>(
        &'a self,
        name: &'a str,
        range: Range<u64>,
    ) -> BoxFuture<'a, Result<Bytes, BlobError>> {
        let read = self
            .objects
            .lock()
            .unwrap()
            .get(name)
            .ok_or_else(|| BlobError(format!("no object {name}")))
            .and_then(|bytes| {
                bytes
                    .get(range.start as usize..range.end as usize)
                    .map(Bytes::copy_from_slice)
                    .ok_or_else(|| BlobError(format!("{range:?} is outside {name}")))
            });
        if let Ok(bytes) = &read {
            self.read.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        Box::pin(async move { read })
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<String>, BlobError>> {
        let names = self
            .objects
            .lock()
            .unwrap()
            .keys()
            .filter(|name| name.starts_with(prefix))
            .take(limit)
            .cloned()
            .collect();
        Box::pin(async move { Ok(names) })
    }

    fn delete<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        if self.refusing_deletes.load(Ordering::Relaxed) {
            return Box::pin(async move { Err(BlobError(format!("won't delete {name}"))) });
        }
        self.objects.lock().unwrap().remove(name);
        Box::pin(async { Ok(()) })
    }

    fn delete_once<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), BlobError>> {
        self.delete(name)
    }
}
