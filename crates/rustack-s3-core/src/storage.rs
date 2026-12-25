//! In-memory storage backend for S3 object body data.
//!
//! Objects below a configurable threshold are kept in memory as [`Bytes`].
//! Objects above the threshold are spilled to temporary files on disk.
//!
//! The [`InMemoryStorage`] type is thread-safe and uses [`DashMap`] for
//! concurrent access to stored objects and multipart parts.
//!
//! # Spillover to Disk
//!
//! When object data exceeds the configured `max_memory_size`, the bytes
//! are written to a temporary file via the [`tempfile`] crate. On-disk data
//! is automatically cleaned up when the entry is removed from the map (via
//! the internal stored data `Drop` implementation).

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tracing::{debug, trace, warn};

use crate::{checksums, error::S3ServiceError};

/// Default global memory budget for in-memory staged S3 objects (512 MiB).
const DEFAULT_S3_MEMORY_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

/// Global atomic memory budget shared across in-memory staged S3 uploads so
/// concurrent uploads spill gracefully to disk before risking OOM.
#[derive(Debug)]
struct S3MemoryBudget {
    used: AtomicU64,
    limit: u64,
}

impl S3MemoryBudget {
    fn global() -> &'static Self {
        static BUDGET: OnceLock<S3MemoryBudget> = OnceLock::new();
        BUDGET.get_or_init(|| {
            let limit = rustack_core::settings::var("S3_MEMORY_BUDGET_BYTES")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(DEFAULT_S3_MEMORY_BUDGET_BYTES);
            S3MemoryBudget {
                used: AtomicU64::new(0),
                limit,
            }
        })
    }

    fn try_reserve(&self, bytes: u64) -> bool {
        if bytes == 0 {
            return true;
        }
        let mut current = self.used.load(Ordering::Relaxed);
        loop {
            let Some(next) = current.checked_add(bytes) else {
                return false;
            };
            if next > self.limit {
                return false;
            }
            match self.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    fn release(&self, bytes: u64) {
        if bytes > 0 {
            self.used.fetch_sub(bytes, Ordering::AcqRel);
        }
    }
}

/// Backing payload for a validated [`StagedUpload`].
enum StagedPayload {
    /// Small object kept entirely in memory for zero-syscall, zero-copy reads.
    InMemory { data: Bytes, reserved_bytes: u64 },
    /// Large object spilled to a private temporary file; removed asynchronously
    /// on last drop so Tokio worker threads are never blocked by `unlink()`.
    OnDisk(Option<tempfile::TempPath>),
}

impl std::fmt::Debug for StagedPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InMemory { data, .. } => f
                .debug_struct("InMemory")
                .field("size", &data.len())
                .finish(),
            Self::OnDisk(path) => f.debug_tuple("OnDisk").field(path).finish(),
        }
    }
}

impl Drop for StagedPayload {
    fn drop(&mut self) {
        match self {
            Self::InMemory { reserved_bytes, .. } => {
                S3MemoryBudget::global().release(*reserved_bytes);
                *reserved_bytes = 0;
            }
            Self::OnDisk(path) => {
                if let Some(temp_path) = path.take() {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn_blocking(move || drop(temp_path));
                    } else {
                        drop(temp_path);
                    }
                }
            }
        }
    }
}

/// Immutable, unpublished upload data; kept in memory below the spill threshold
/// and spilled to a temporary file above it (removed on last drop).
#[derive(Debug)]
pub struct StagedUpload {
    payload: StagedPayload,
    size: u64,
    hashes: checksums::HasherResult,
    sha256_hex: Option<String>,
}

impl StagedUpload {
    /// Return the in-memory bytes directly if this upload was not spilled to disk.
    #[must_use]
    pub fn as_bytes(&self) -> Option<&Bytes> {
        match &self.payload {
            StagedPayload::InMemory { data, .. } => Some(data),
            StagedPayload::OnDisk(_) => None,
        }
    }

    /// Return the precomputed lowercase hex SHA-256 digest when computed during upload.
    #[must_use]
    pub fn sha256_hex(&self) -> Option<&str> {
        self.sha256_hex.as_deref()
    }

    /// Open the immutable on-disk upload for bounded reads.
    ///
    /// # Errors
    /// Returns an error if the upload is stored in memory or the file cannot be opened.
    pub async fn open(&self) -> Result<tokio::fs::File, std::io::Error> {
        let path = self.path().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "in-memory staged upload has no file handle",
            )
        })?;
        tokio::time::timeout(Duration::from_secs(5), tokio::fs::File::open(path)).await?
    }

    /// Size of decoded object bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Incrementally computed checksums over decoded object bytes.
    #[must_use]
    pub fn hashes(&self) -> &checksums::HasherResult {
        &self.hashes
    }

    /// Return a checksum computed while staging the object (or computed on-the-fly
    /// for in-memory uploads when an algorithm was not pre-selected).
    pub fn checksum(
        &self,
        algorithm: checksums::ChecksumAlgorithm,
    ) -> Result<String, S3ServiceError> {
        if let Some(found) = self
            .hashes
            .checksums
            .iter()
            .find(|value| value.algorithm == algorithm)
        {
            return Ok(found.value.clone());
        }
        if let Some(bytes) = self.as_bytes() {
            return Ok(checksums::compute_checksum(algorithm, bytes));
        }
        Err(S3ServiceError::Internal(anyhow::anyhow!(
            "missing staged checksum"
        )))
    }

    /// Validate an optional Content-MD5 declaration against staged bytes.
    pub fn validate_md5(&self, declared: Option<&str>) -> Result<(), S3ServiceError> {
        use base64::Engine as _;
        if let Some(declared) = declared {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(declared)
                .map_err(|_| S3ServiceError::BadDigest)?;
            if hex::encode(bytes) != self.hashes.md5_hex {
                return Err(S3ServiceError::BadDigest);
            }
        }
        Ok(())
    }

    /// Private generated file location when spilled to disk (`None` if in memory).
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match &self.payload {
            StagedPayload::InMemory { .. } => None,
            StagedPayload::OnDisk(path) => path.as_deref(),
        }
    }
}

/// Immutable file or memory buffer and validated byte range for a download.
#[derive(Debug, Clone)]
pub struct StagedRead {
    /// Keep the immutable payload alive until the response finishes.
    pub upload: Arc<StagedUpload>,
    /// First byte of the selected range.
    pub offset: u64,
    /// Number of bytes to deliver.
    pub length: u64,
}

impl StagedRead {
    /// Read a proxy-sized object range with a pre-allocation cap and IO deadline.
    /// # Errors
    /// Rejects oversized ranges before opening the file and propagates read errors.
    pub async fn collect_bounded(&self, limit: u64) -> Result<Bytes, std::io::Error> {
        if self.length > limit
            || self
                .offset
                .checked_add(self.length)
                .is_none_or(|end| end > self.upload.size())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "object range exceeds proxy budget",
            ));
        }
        if let Some(bytes) = self.upload.as_bytes() {
            let start = usize::try_from(self.offset).map_err(std::io::Error::other)?;
            let end = usize::try_from(self.offset + self.length).map_err(std::io::Error::other)?;
            return Ok(bytes.slice(start..end));
        }
        let read = async {
            use tokio::io::AsyncSeekExt as _;
            let mut file = self.upload.open().await?;
            file.seek(std::io::SeekFrom::Start(self.offset)).await?;
            let mut remaining = self.length;
            let mut data = Vec::new();
            let mut buffer = vec![0; 64 * 1024];
            while remaining != 0 {
                let max = usize::try_from(remaining.min(buffer.len() as u64))
                    .map_err(std::io::Error::other)?;
                let target = buffer
                    .get_mut(..max)
                    .ok_or_else(|| std::io::Error::other("invalid read length"))?;
                let count = file.read(target).await?;
                if count == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "truncated stored object",
                    ));
                }
                rustack_core::http::append_bounded(
                    &mut data,
                    target
                        .get(..count)
                        .ok_or_else(|| std::io::Error::other("invalid read count"))?,
                    limit,
                )
                .map_err(std::io::Error::other)?;
                remaining = remaining.saturating_sub(count as u64);
            }
            Ok(Bytes::from(data))
        };
        tokio::time::timeout(
            Duration::from_secs(rustack_core::settings::budgets().body_total_seconds),
            read,
        )
        .await?
    }
}

enum UploadTarget {
    InMemory {
        buffer: BytesMut,
        reserved_bytes: u64,
    },
    OnDisk {
        file: tokio::fs::File,
        path: Option<tempfile::TempPath>,
    },
}

impl std::fmt::Debug for UploadTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InMemory { buffer, .. } => f
                .debug_struct("InMemory")
                .field("len", &buffer.len())
                .finish(),
            Self::OnDisk { path, .. } => f.debug_struct("OnDisk").field("path", path).finish(),
        }
    }
}

impl Drop for UploadTarget {
    fn drop(&mut self) {
        match self {
            Self::InMemory { reserved_bytes, .. } => {
                S3MemoryBudget::global().release(*reserved_bytes);
                *reserved_bytes = 0;
            }
            Self::OnDisk { path, .. } => {
                if let Some(temp_path) = path.take() {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn_blocking(move || drop(temp_path));
                    } else {
                        drop(temp_path);
                    }
                }
            }
        }
    }
}

/// Adaptive bounded-memory staging writer: keeps small objects in memory with
/// zero disk syscalls and lazily spills to a private temp file once the per-object
/// threshold or global memory budget is exceeded.
#[derive(Debug)]
pub struct UploadWriter {
    target: UploadTarget,
    memory_threshold: usize,
    size: u64,
    hasher: checksums::StreamingHasher,
    sha256: Option<sha2::Sha256>,
}

impl UploadWriter {
    /// All supported S3 checksum algorithms.
    pub const ALL_CHECKSUMS: &'static [checksums::ChecksumAlgorithm] = &[
        checksums::ChecksumAlgorithm::Crc32,
        checksums::ChecksumAlgorithm::Crc32c,
        checksums::ChecksumAlgorithm::Crc64Nvme,
        checksums::ChecksumAlgorithm::Sha1,
        checksums::ChecksumAlgorithm::Sha256,
    ];

    /// Create an adaptive staging writer with default memory threshold and all checksums.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn new() -> Result<Self, std::io::Error> {
        Ok(Self::with_options(
            DEFAULT_MAX_MEMORY_SIZE,
            Self::ALL_CHECKSUMS,
            false,
        ))
    }

    /// Create an adaptive staging writer with explicit memory threshold,
    /// selected checksum algorithms, and optional single-pass hex SHA-256 tracking.
    #[must_use]
    pub fn with_options(
        memory_threshold: usize,
        algorithms: &[checksums::ChecksumAlgorithm],
        track_sha256_hex: bool,
    ) -> Self {
        use sha2::Digest as _;
        Self {
            target: UploadTarget::InMemory {
                buffer: BytesMut::new(),
                reserved_bytes: 0,
            },
            memory_threshold,
            size: 0,
            hasher: checksums::StreamingHasher::new(algorithms),
            sha256: track_sha256_hex.then(sha2::Sha256::new),
        }
    }

    /// Spill any buffered in-memory bytes to a private temporary file.
    async fn spill_to_disk(&mut self) -> Result<(), std::io::Error> {
        let buffered = match &mut self.target {
            UploadTarget::InMemory {
                buffer,
                reserved_bytes,
            } => {
                let data = std::mem::take(buffer);
                S3MemoryBudget::global().release(*reserved_bytes);
                *reserved_bytes = 0;
                data
            }
            UploadTarget::OnDisk { .. } => return Ok(()),
        };
        let temporary = tokio::task::spawn_blocking(tempfile::NamedTempFile::new).await??;
        let (file, path) = temporary.into_parts();
        let mut async_file = tokio::fs::File::from_std(file);
        if !buffered.is_empty() {
            tokio::time::timeout(Duration::from_secs(5), async_file.write_all(&buffered)).await??;
        }
        self.target = UploadTarget::OnDisk {
            file: async_file,
            path: Some(path),
        };
        Ok(())
    }

    /// Write one decoded frame with independent storage deadline and size enforcement.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), std::io::Error> {
        use sha2::Digest as _;
        let next_size = self
            .size
            .checked_add(data.len() as u64)
            .filter(|size| *size <= rustack_core::settings::budgets().s3_object_body_bytes)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "S3 object exceeds 5 GiB")
            })?;

        if matches!(self.target, UploadTarget::InMemory { .. }) {
            let exceeds_threshold =
                usize::try_from(next_size).map_or(true, |s| s > self.memory_threshold);
            let can_keep_in_mem =
                !exceeds_threshold && S3MemoryBudget::global().try_reserve(data.len() as u64);
            if can_keep_in_mem {
                if let UploadTarget::InMemory {
                    buffer,
                    reserved_bytes,
                } = &mut self.target
                {
                    buffer.extend_from_slice(data);
                    *reserved_bytes = reserved_bytes.saturating_add(data.len() as u64);
                }
            } else {
                self.spill_to_disk().await?;
                if let UploadTarget::OnDisk { file, .. } = &mut self.target {
                    tokio::time::timeout(Duration::from_secs(5), file.write_all(data)).await??;
                }
            }
        } else if let UploadTarget::OnDisk { file, .. } = &mut self.target {
            tokio::time::timeout(Duration::from_secs(5), file.write_all(data)).await??;
        }

        self.hasher.update(data);
        if let Some(ref mut sha256) = self.sha256 {
            sha256.update(data);
        }
        self.size = next_size;
        Ok(())
    }

    /// Flush and freeze the upload; this does not publish it into object storage.
    pub async fn finish(mut self) -> Result<StagedUpload, std::io::Error> {
        use sha2::Digest as _;
        let payload = match &mut self.target {
            UploadTarget::InMemory {
                buffer,
                reserved_bytes,
            } => {
                let data = std::mem::take(buffer).freeze();
                let reserved = *reserved_bytes;
                *reserved_bytes = 0;
                StagedPayload::InMemory {
                    data,
                    reserved_bytes: reserved,
                }
            }
            UploadTarget::OnDisk { file, path } => {
                tokio::time::timeout(Duration::from_secs(5), file.flush()).await??;
                StagedPayload::OnDisk(path.take())
            }
        };
        let sha256_hex = self
            .sha256
            .take()
            .map(|digest| hex::encode(digest.finalize()));
        let hashes =
            std::mem::replace(&mut self.hasher, checksums::StreamingHasher::new(&[])).finish();
        Ok(StagedUpload {
            payload,
            size: self.size,
            hashes,
            sha256_hex,
        })
    }
}

/// Composite key identifying a stored object: `(bucket, key, version_id)`.
type StorageKey = (String, String, String);

/// Composite key identifying a multipart part: `(bucket, upload_id, part_number)`.
type PartKey = (String, String, u32);

/// Default maximum object size (in bytes) kept in memory before spilling to
/// disk. Objects larger than this threshold are written to temporary files.
///
/// The default is 512 KiB.
const DEFAULT_MAX_MEMORY_SIZE: usize = 524_288;

// ---------------------------------------------------------------------------
// WriteResult
// ---------------------------------------------------------------------------

/// Result of writing data to storage.
///
/// Contains the computed ETag, data size, and raw MD5 hex digest for the
/// written object or part.
#[derive(Debug, Clone)]
pub struct WriteResult {
    /// The ETag (quoted hex MD5) of the written data.
    pub etag: String,
    /// The size in bytes.
    pub size: u64,
    /// The MD5 hex digest (unquoted).
    pub md5_hex: String,
}

/// Object data with its content and checksums ready to publish.
#[derive(Debug)]
pub(crate) struct PreparedObject {
    data: StoredData,
    pub(crate) result: WriteResult,
}

impl PreparedObject {
    pub(crate) fn staged(upload: Arc<StagedUpload>) -> Self {
        let md5_hex = upload.hashes.md5_hex.clone();
        let result = WriteResult {
            etag: format!("\"{md5_hex}\""),
            size: upload.size,
            md5_hex,
        };
        Self {
            data: StoredData::Staged(upload),
            result,
        }
    }

    pub(crate) fn staged_checksum(
        &self,
        algorithm: checksums::ChecksumAlgorithm,
    ) -> Result<String, S3ServiceError> {
        match &self.data {
            StoredData::Staged(upload) => upload.checksum(algorithm),
            _ => Err(S3ServiceError::Internal(anyhow::anyhow!(
                "missing assembled multipart artifact"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// StoredData
// ---------------------------------------------------------------------------

/// Internal representation of stored data.
///
/// Small objects are kept in memory as [`Bytes`]. Large objects are spilled
/// to a temporary file on disk. When a [`StoredData::OnDisk`] value is
/// dropped, the temporary file is removed.
enum StoredData {
    /// Validated staged data shared with active readers.
    Staged(Arc<StagedUpload>),
    /// Small objects kept entirely in memory.
    InMemory {
        /// The raw object bytes.
        data: Bytes,
    },
    /// Large objects spilled to a temp file.
    OnDisk {
        /// Path to the temporary file.
        path: PathBuf,
        /// Size of the stored data in bytes.
        size: u64,
    },
}

impl std::fmt::Debug for StoredData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Staged(upload) => f.debug_tuple("Staged").field(&upload.size()).finish(),
            Self::InMemory { data } => f
                .debug_struct("InMemory")
                .field("size", &data.len())
                .finish(),
            Self::OnDisk { path, size } => f
                .debug_struct("OnDisk")
                .field("path", path)
                .field("size", size)
                .finish(),
        }
    }
}

impl Drop for StoredData {
    fn drop(&mut self) {
        if let Self::OnDisk { path, .. } = self {
            let path = path.clone();
            // Spawn async file removal on the tokio runtime. If no runtime is
            // active (e.g. during test teardown), the file will be cleaned up
            // by the OS temp-dir reaper.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(e) = tokio::fs::remove_file(&path).await {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            warn!(path = %path.display(), error = %e, "failed to remove temp file");
                        }
                    } else {
                        trace!(path = %path.display(), "removed temp file");
                    }
                });
            }
        }
    }
}

impl StoredData {
    async fn append_to(&self, writer: &mut UploadWriter) -> Result<String, S3ServiceError> {
        let mut hasher = checksums::StreamingHasher::new(&[]);
        if let Self::InMemory { data } = self {
            writer
                .write(data)
                .await
                .map_err(|error| S3ServiceError::Internal(error.into()))?;
            hasher.update(data);
        } else if let Self::Staged(upload) = self
            && let Some(data) = upload.as_bytes()
        {
            writer
                .write(data)
                .await
                .map_err(|error| S3ServiceError::Internal(error.into()))?;
            hasher.update(data);
        } else {
            let mut file = match self {
                Self::Staged(upload) => upload.open().await,
                Self::OnDisk { path, .. } => {
                    tokio::time::timeout(Duration::from_secs(5), tokio::fs::File::open(path))
                        .await
                        .map_err(|error| S3ServiceError::Internal(error.into()))?
                }
                Self::InMemory { .. } => {
                    return Err(S3ServiceError::Internal(anyhow::anyhow!(
                        "unexpected storage variant"
                    )));
                }
            }
            .map_err(|error| S3ServiceError::Internal(error.into()))?;
            let mut buffer = vec![0; 64 * 1024];
            loop {
                let length = tokio::time::timeout(Duration::from_secs(5), file.read(&mut buffer))
                    .await
                    .map_err(|error| S3ServiceError::Internal(error.into()))?
                    .map_err(|error| S3ServiceError::Internal(error.into()))?;
                if length == 0 {
                    break;
                }
                let data = buffer.get(..length).ok_or_else(|| {
                    S3ServiceError::Internal(anyhow::anyhow!("invalid file read length"))
                })?;
                hasher.update(data);
                writer
                    .write(data)
                    .await
                    .map_err(|error| S3ServiceError::Internal(error.into()))?;
            }
        }
        Ok(hasher.finish().md5_hex)
    }

    /// Read the full data from this stored entry.
    async fn read_all(&self) -> Result<Bytes, S3ServiceError> {
        match self {
            Self::Staged(upload) => {
                if let Some(bytes) = upload.as_bytes() {
                    return Ok(bytes.clone());
                }
                if upload.size() > rustack_core::http::UPSTREAM_BODY_LIMIT {
                    return Err(S3ServiceError::Internal(anyhow::anyhow!(
                        "large object requires streaming read"
                    )));
                }
                let mut file = upload
                    .open()
                    .await
                    .map_err(|e| S3ServiceError::Internal(e.into()))?;
                let mut data = Vec::new();
                tokio::time::timeout(Duration::from_secs(30), file.read_to_end(&mut data))
                    .await
                    .map_err(|e| S3ServiceError::Internal(e.into()))?
                    .map_err(|e| S3ServiceError::Internal(e.into()))?;
                Ok(Bytes::from(data))
            }
            Self::InMemory { data } => Ok(data.clone()),
            Self::OnDisk { path, size } => {
                let mut file = tokio::fs::File::open(path).await.map_err(|e| {
                    S3ServiceError::Internal(anyhow::anyhow!(
                        "failed to open temp file {}: {e}",
                        path.display()
                    ))
                })?;
                let capacity = usize::try_from(*size).unwrap_or(usize::MAX);
                let mut buf = Vec::with_capacity(capacity);
                file.read_to_end(&mut buf).await.map_err(|e| {
                    S3ServiceError::Internal(anyhow::anyhow!(
                        "failed to read temp file {}: {e}",
                        path.display()
                    ))
                })?;
                Ok(Bytes::from(buf))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// InMemoryStorage
// ---------------------------------------------------------------------------

/// In-memory storage with automatic spillover to tempfiles for large objects.
///
/// Thread-safe: uses [`DashMap`] for concurrent access. Objects larger than
/// the configured `max_memory_size` are transparently written to
/// temporary files and read back on demand.
///
/// # Examples
///
/// ```
/// use bytes::Bytes;
/// use rustack_s3_core::storage::InMemoryStorage;
///
/// # tokio_test::block_on(async {
/// let storage = InMemoryStorage::new(1024);
/// let result = storage
///     .write_object("my-bucket", "hello.txt", "null", Bytes::from("hello"))
///     .await
///     .unwrap();
/// assert_eq!(result.size, 5);
///
/// let data = storage
///     .read_object("my-bucket", "hello.txt", "null", None)
///     .await
///     .unwrap();
/// assert_eq!(data.as_ref(), b"hello");
/// # });
/// ```
pub struct InMemoryStorage {
    /// Object data keyed by `(bucket, key, version_id)`.
    objects: DashMap<StorageKey, Arc<StoredData>>,
    /// Multipart part data keyed by `(bucket, upload_id, part_number)`.
    parts: DashMap<PartKey, StoredData>,
    /// Max size in bytes for in-memory storage before spilling to disk.
    max_memory_size: usize,
}

impl std::fmt::Debug for InMemoryStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryStorage")
            .field("objects_count", &self.objects.len())
            .field("parts_count", &self.parts.len())
            .field("max_memory_size", &self.max_memory_size)
            .finish()
    }
}

impl Default for InMemoryStorage {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_MEMORY_SIZE)
    }
}

impl InMemoryStorage {
    /// Create a new storage backend with the given memory threshold.
    ///
    /// Objects larger than `max_memory_size` bytes are spilled to temporary
    /// files on disk.
    #[must_use]
    pub fn new(max_memory_size: usize) -> Self {
        debug!(max_memory_size, "creating InMemoryStorage");
        Self {
            objects: DashMap::new(),
            parts: DashMap::new(),
            max_memory_size,
        }
    }

    /// Return live bytes charged against the global in-memory S3 staging budget.
    #[must_use]
    pub fn memory_used_bytes(&self) -> u64 {
        S3MemoryBudget::global().used.load(Ordering::Relaxed)
    }

    /// Return the default maximum in-memory object size (512 KiB).
    #[must_use]
    pub fn default_max_memory_size() -> usize {
        DEFAULT_MAX_MEMORY_SIZE
    }

    /// Store object data. Computes MD5 and returns a [`WriteResult`].
    ///
    /// If the data exceeds the configured memory threshold, it is spilled
    /// to a temporary file on disk.
    ///
    /// # Errors
    ///
    /// Returns [`S3ServiceError::Internal`] if the temporary file cannot be
    /// created or written.
    pub async fn write_object(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        data: Bytes,
    ) -> Result<WriteResult, S3ServiceError> {
        let prepared = self.prepare_object(data).await?;
        Ok(self.publish_object(bucket, key, version_id, prepared))
    }

    pub(crate) async fn prepare_object(
        &self,
        data: Bytes,
    ) -> Result<PreparedObject, S3ServiceError> {
        let md5_hex = checksums::compute_md5(&data);
        let result = WriteResult {
            etag: format!("\"{md5_hex}\""),
            size: data.len() as u64,
            md5_hex,
        };
        Ok(PreparedObject {
            data: self.store_data(data).await?,
            result,
        })
    }

    /// Publish prepared bytes at the same commit point as the object metadata.
    pub(crate) fn publish_object(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        prepared: PreparedObject,
    ) -> WriteResult {
        trace!(
            bucket,
            key,
            version_id,
            size = prepared.result.size,
            "stored object data"
        );
        self.objects.insert(
            (bucket.to_owned(), key.to_owned(), version_id.to_owned()),
            Arc::new(prepared.data),
        );
        prepared.result
    }

    /// Publish a fully validated immutable staged object without copying its bytes.
    #[must_use]
    pub fn write_staged_object(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        upload: Arc<StagedUpload>,
    ) -> WriteResult {
        self.publish_object(bucket, key, version_id, PreparedObject::staged(upload))
    }

    /// Publish a fully validated immutable staged multipart part.
    #[must_use]
    pub fn write_staged_part(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number: u32,
        upload: Arc<StagedUpload>,
    ) -> WriteResult {
        let result = WriteResult {
            etag: format!("\"{}\"", upload.hashes.md5_hex),
            size: upload.size,
            md5_hex: upload.hashes.md5_hex.clone(),
        };
        self.parts.insert(
            (bucket.to_owned(), upload_id.to_owned(), part_number),
            StoredData::Staged(upload),
        );
        result
    }

    /// Return a shared immutable staged object for streaming HTTP responses.
    #[must_use]
    pub fn staged_object(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Option<Arc<StagedUpload>> {
        self.objects
            .get(&(bucket.to_owned(), key.to_owned(), version_id.to_owned()))
            .and_then(|entry| {
                if let StoredData::Staged(upload) = entry.value().as_ref() {
                    Some(Arc::clone(upload))
                } else {
                    None
                }
            })
    }

    /// Read object data. Returns the full [`Bytes`] for the object.
    ///
    /// If `range` is specified as `(start, end)` (inclusive on both ends),
    /// only that byte range is returned.
    ///
    /// # Errors
    ///
    /// - [`S3ServiceError::NoSuchKey`] if the object is not found.
    /// - [`S3ServiceError::InvalidRange`] if the range is out of bounds.
    /// - [`S3ServiceError::Internal`] if the on-disk file cannot be read.
    pub async fn read_object(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
        range: Option<(u64, u64)>,
    ) -> Result<Bytes, S3ServiceError> {
        let storage_key = (bucket.to_owned(), key.to_owned(), version_id.to_owned());
        // Keep the data alive without holding a shard lock during disk I/O.
        let data = self
            .objects
            .get(&storage_key)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| S3ServiceError::NoSuchKey {
                key: key.to_owned(),
            })?;

        let all_data = data.read_all().await?;

        match range {
            Some((start, end)) => {
                let data_len = all_data.len();
                let start_idx = usize::try_from(start).map_err(|_| S3ServiceError::InvalidRange)?;
                let end_idx = usize::try_from(end).map_err(|_| S3ServiceError::InvalidRange)?;
                if start_idx >= data_len || end_idx >= data_len || start_idx > end_idx {
                    return Err(S3ServiceError::InvalidRange);
                }
                Ok(all_data.slice(start_idx..=end_idx))
            }
            None => Ok(all_data),
        }
    }

    /// Copy object data from one location to another.
    ///
    /// Reads the source object data, then writes it to the destination
    /// location. Returns a [`WriteResult`] for the destination object.
    ///
    /// # Errors
    ///
    /// - [`S3ServiceError::NoSuchKey`] if the source object is not found.
    /// - [`S3ServiceError::Internal`] if disk I/O fails.
    pub async fn copy_object(
        &self,
        src_bucket: &str,
        src_key: &str,
        src_version_id: &str,
        dst_bucket: &str,
        dst_key: &str,
        dst_version_id: &str,
    ) -> Result<WriteResult, S3ServiceError> {
        let prepared = self
            .prepare_copy(src_bucket, src_key, src_version_id)
            .await?;
        Ok(self.publish_object(dst_bucket, dst_key, dst_version_id, prepared))
    }

    pub(crate) async fn prepare_copy(
        &self,
        bucket: &str,
        key: &str,
        version_id: &str,
    ) -> Result<PreparedObject, S3ServiceError> {
        if let Some(upload) = self.staged_object(bucket, key, version_id) {
            return Ok(PreparedObject::staged(upload));
        }
        let data = self.read_object(bucket, key, version_id, None).await?;
        self.prepare_object(data).await
    }

    /// Delete object data.
    ///
    /// Removes the stored data for the given object key. If the data was on
    /// disk, the temporary file is cleaned up via the [`Drop`] implementation.
    /// This is a no-op if the object does not exist.
    pub fn delete_object(&self, bucket: &str, key: &str, version_id: &str) {
        let storage_key = (bucket.to_owned(), key.to_owned(), version_id.to_owned());
        if self.objects.remove(&storage_key).is_some() {
            trace!(bucket, key, version_id, "deleted object data");
        }
    }

    /// Store a multipart part.
    ///
    /// Computes MD5 and returns a [`WriteResult`]. If the part data exceeds
    /// the memory threshold, it is spilled to a temporary file.
    ///
    /// # Errors
    ///
    /// Returns [`S3ServiceError::Internal`] if the temporary file cannot be
    /// created or written.
    pub async fn write_part(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number: u32,
        data: Bytes,
    ) -> Result<WriteResult, S3ServiceError> {
        let md5_hex = checksums::compute_md5(&data);
        let etag = format!("\"{md5_hex}\"");
        let size = data.len() as u64;

        let stored = self.store_data(data).await?;

        trace!(bucket, upload_id, part_number, size, "stored part data");
        self.parts.insert(
            (bucket.to_owned(), upload_id.to_owned(), part_number),
            stored,
        );

        Ok(WriteResult {
            etag,
            size,
            md5_hex,
        })
    }

    /// Read a multipart part's data.
    ///
    /// # Errors
    ///
    /// - [`S3ServiceError::InvalidPart`] if the part does not exist.
    /// - [`S3ServiceError::Internal`] if the on-disk file cannot be read.
    pub async fn read_part(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number: u32,
    ) -> Result<Bytes, S3ServiceError> {
        let part_key = (bucket.to_owned(), upload_id.to_owned(), part_number);
        let entry = self
            .parts
            .get(&part_key)
            .ok_or(S3ServiceError::InvalidPart)?;

        entry.value().read_all().await
    }

    /// Assemble parts into a final object. Concatenates part data in order.
    ///
    /// Returns a tuple of `(WriteResult, Vec<String>)` where the vector
    /// contains the individual (unquoted) MD5 hex digests for each part.
    /// The [`WriteResult::etag`] is a composite ETag in the format
    /// `"<md5>-<part_count>"`.
    ///
    /// # Errors
    ///
    /// - [`S3ServiceError::InvalidPart`] if any requested part does not exist.
    /// - [`S3ServiceError::Internal`] if disk I/O fails.
    pub async fn complete_multipart(
        &self,
        bucket: &str,
        upload_id: &str,
        key: &str,
        version_id: &str,
        part_numbers: &[u32],
    ) -> Result<(WriteResult, Vec<String>), S3ServiceError> {
        let (prepared, part_md5_hexes) = self
            .prepare_multipart(bucket, upload_id, part_numbers)
            .await?;
        let result = self.publish_object(bucket, key, version_id, prepared);
        self.abort_multipart(bucket, upload_id);
        Ok((result, part_md5_hexes))
    }

    pub(crate) async fn prepare_multipart(
        &self,
        bucket: &str,
        upload_id: &str,
        part_numbers: &[u32],
    ) -> Result<(PreparedObject, Vec<String>), S3ServiceError> {
        let mut writer = UploadWriter::new()
            .await
            .map_err(|error| S3ServiceError::Internal(error.into()))?;
        let mut part_md5_hexes = Vec::with_capacity(part_numbers.len());
        for &part_number in part_numbers {
            let entry = self
                .parts
                .get(&(bucket.to_owned(), upload_id.to_owned(), part_number))
                .ok_or(S3ServiceError::InvalidPart)?;
            part_md5_hexes.push(entry.value().append_to(&mut writer).await?);
        }
        let upload = Arc::new(
            writer
                .finish()
                .await
                .map_err(|error| S3ServiceError::Internal(error.into()))?,
        );
        let size = upload.size();

        // Compute composite ETag: MD5-of-concatenated-MD5s with part count suffix.
        let etag = checksums::compute_multipart_etag(&part_md5_hexes, part_numbers.len());

        // The md5_hex for the composite result is the hash portion of the ETag
        // (without quotes and without the -N suffix).
        let composite_md5 = etag
            .trim_matches('"')
            .split('-')
            .next()
            .unwrap_or_default()
            .to_owned();

        Ok((
            PreparedObject {
                data: StoredData::Staged(upload),
                result: WriteResult {
                    etag,
                    size,
                    md5_hex: composite_md5,
                },
            },
            part_md5_hexes,
        ))
    }

    /// Delete all parts for a multipart upload.
    ///
    /// Removes all stored part data associated with the given upload ID.
    /// Temporary files are cleaned up automatically via [`Drop`].
    pub fn abort_multipart(&self, bucket: &str, upload_id: &str) {
        self.parts.retain(|key, _| {
            let matches = key.0 == bucket && key.1 == upload_id;
            if matches {
                trace!(bucket, upload_id, part_number = key.2, "removing part data");
            }
            !matches
        });
    }

    /// Delete all data (objects and parts) for a bucket.
    ///
    /// This removes both object data and any in-progress multipart part data
    /// associated with the bucket.
    pub fn delete_bucket_data(&self, bucket: &str) {
        let obj_before = self.objects.len();
        self.objects.retain(|key, _| key.0 != bucket);
        let obj_removed = obj_before - self.objects.len();

        let part_removed = self.remove_parts_by_bucket(bucket);

        debug!(
            bucket,
            objects_removed = obj_removed,
            parts_removed = part_removed,
            "deleted all bucket data"
        );
    }

    /// Reset all storage, removing every object and part.
    pub fn reset(&self) {
        debug!("resetting all storage data");
        self.objects.clear();
        self.parts.clear();
    }

    // -----------------------------------------------------------------------
    // Private helpers
    // -----------------------------------------------------------------------

    /// Store data either in memory or on disk, depending on size.
    async fn store_data(&self, data: Bytes) -> Result<StoredData, S3ServiceError> {
        if data.len() > self.max_memory_size {
            self.spill_to_disk(&data).await
        } else {
            Ok(StoredData::InMemory { data })
        }
    }

    /// Write data to a temporary file and return an [`StoredData::OnDisk`].
    async fn spill_to_disk(&self, data: &[u8]) -> Result<StoredData, S3ServiceError> {
        let size = data.len() as u64;

        // Create the temp file synchronously (tempfile::NamedTempFile uses
        // the OS temp directory) then persist it so it is not deleted when
        // the NamedTempFile handle is dropped -- we manage cleanup in Drop.
        let temp = tempfile::NamedTempFile::new().map_err(|e| {
            S3ServiceError::Internal(anyhow::anyhow!("failed to create temp file: {e}"))
        })?;
        let path = temp.path().to_path_buf();

        // Persist the named temp file so it is not auto-deleted.
        temp.persist(&path).map_err(|e| {
            S3ServiceError::Internal(anyhow::anyhow!(
                "failed to persist temp file {}: {e}",
                path.display()
            ))
        })?;

        // Write data asynchronously.
        tokio::fs::write(&path, data).await.map_err(|e| {
            S3ServiceError::Internal(anyhow::anyhow!(
                "failed to write temp file {}: {e}",
                path.display()
            ))
        })?;

        trace!(path = %path.display(), size, "spilled data to disk");
        Ok(StoredData::OnDisk { path, size })
    }

    /// Return `(stored_object_entries, stored_part_entries)` counts for diagnostics.
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        (self.objects.len(), self.parts.len())
    }

    /// Remove all part entries whose bucket matches `bucket`.
    /// Returns the number of entries removed.
    fn remove_parts_by_bucket(&self, bucket: &str) -> usize {
        let before = self.parts.len();
        self.parts.retain(|key, _| key.0 != bucket);
        before - self.parts.len()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Threshold for tests: 64 bytes. Anything larger spills to disk.
    const TEST_THRESHOLD: usize = 64;

    fn small_data() -> Bytes {
        Bytes::from("hello world")
    }

    fn large_data() -> Bytes {
        Bytes::from(vec![0xAB_u8; TEST_THRESHOLD + 1])
    }

    // -----------------------------------------------------------------------
    // Small object write / read
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_write_and_read_small_object() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let data = small_data();
        let result = storage
            .write_object("bucket", "key", "null", data.clone())
            .await;
        assert!(result.is_ok());

        let wr = result.unwrap_or_else(|e| panic!("write_object failed: {e}"));
        assert_eq!(wr.size, data.len() as u64);
        assert!(wr.etag.starts_with('"'));
        assert!(wr.etag.ends_with('"'));
        assert_eq!(wr.md5_hex, checksums::compute_md5(&data));

        let read_data = storage
            .read_object("bucket", "key", "null", None)
            .await
            .unwrap_or_else(|e| panic!("read_object failed: {e}"));
        assert_eq!(read_data, data);
    }

    // -----------------------------------------------------------------------
    // Large object write / read (spillover)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_write_and_read_large_object_on_disk() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let data = large_data();
        let wr = storage
            .write_object("bucket", "big", "null", data.clone())
            .await
            .unwrap_or_else(|e| panic!("write_object failed: {e}"));

        assert_eq!(wr.size, data.len() as u64);

        let read_data = storage
            .read_object("bucket", "big", "null", None)
            .await
            .unwrap_or_else(|e| panic!("read_object failed: {e}"));
        assert_eq!(read_data, data);
    }

    // -----------------------------------------------------------------------
    // Range reads
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_read_object_with_range() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let data = Bytes::from("hello world");
        storage
            .write_object("bucket", "key", "null", data)
            .await
            .unwrap_or_else(|e| panic!("write failed: {e}"));

        // Read bytes 0..=4 => "hello"
        let range_data = storage
            .read_object("bucket", "key", "null", Some((0, 4)))
            .await
            .unwrap_or_else(|e| panic!("range read failed: {e}"));
        assert_eq!(range_data.as_ref(), b"hello");

        // Read bytes 6..=10 => "world"
        let range_data = storage
            .read_object("bucket", "key", "null", Some((6, 10)))
            .await
            .unwrap_or_else(|e| panic!("range read failed: {e}"));
        assert_eq!(range_data.as_ref(), b"world");
    }

    #[tokio::test]
    async fn test_should_reject_invalid_range() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        storage
            .write_object("bucket", "key", "null", Bytes::from("abc"))
            .await
            .unwrap_or_else(|e| panic!("write failed: {e}"));

        // start > end
        let result = storage
            .read_object("bucket", "key", "null", Some((2, 1)))
            .await;
        assert!(matches!(result, Err(S3ServiceError::InvalidRange)));

        // end out of bounds
        let result = storage
            .read_object("bucket", "key", "null", Some((0, 100)))
            .await;
        assert!(matches!(result, Err(S3ServiceError::InvalidRange)));
    }

    // -----------------------------------------------------------------------
    // Copy object
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_copy_object() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let data = small_data();
        storage
            .write_object("src-bucket", "src-key", "null", data.clone())
            .await
            .unwrap_or_else(|e| panic!("write failed: {e}"));

        let wr = storage
            .copy_object(
                "src-bucket",
                "src-key",
                "null",
                "dst-bucket",
                "dst-key",
                "v1",
            )
            .await
            .unwrap_or_else(|e| panic!("copy failed: {e}"));
        assert_eq!(wr.size, data.len() as u64);

        let dst_data = storage
            .read_object("dst-bucket", "dst-key", "v1", None)
            .await
            .unwrap_or_else(|e| panic!("read dst failed: {e}"));
        assert_eq!(dst_data, data);

        // Source still exists.
        let src_data = storage
            .read_object("src-bucket", "src-key", "null", None)
            .await
            .unwrap_or_else(|e| panic!("read src failed: {e}"));
        assert_eq!(src_data, data);
    }

    #[tokio::test]
    async fn test_should_return_error_on_copy_nonexistent_source() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let result = storage
            .copy_object("bucket", "missing", "null", "dst", "key", "null")
            .await;
        assert!(matches!(result, Err(S3ServiceError::NoSuchKey { .. })));
    }

    // -----------------------------------------------------------------------
    // Delete object
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_delete_object() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        storage
            .write_object("bucket", "key", "null", small_data())
            .await
            .unwrap_or_else(|e| panic!("write failed: {e}"));

        storage.delete_object("bucket", "key", "null");

        let result = storage.read_object("bucket", "key", "null", None).await;
        assert!(matches!(result, Err(S3ServiceError::NoSuchKey { .. })));
    }

    #[tokio::test]
    async fn test_should_not_panic_on_delete_nonexistent() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        // Should be a no-op, not panic.
        storage.delete_object("bucket", "ghost", "null");
    }

    // -----------------------------------------------------------------------
    // Multipart write / read / complete / abort
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_write_and_read_part() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let data = Bytes::from("part-data");
        let wr = storage
            .write_part("bucket", "upload-1", 1, data.clone())
            .await
            .unwrap_or_else(|e| panic!("write_part failed: {e}"));

        assert_eq!(wr.size, data.len() as u64);

        let read = storage
            .read_part("bucket", "upload-1", 1)
            .await
            .unwrap_or_else(|e| panic!("read_part failed: {e}"));
        assert_eq!(read, data);
    }

    #[tokio::test]
    async fn test_should_return_error_on_read_missing_part() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let result = storage.read_part("bucket", "upload-1", 99).await;
        assert!(matches!(result, Err(S3ServiceError::InvalidPart)));
    }

    #[tokio::test]
    async fn test_should_complete_multipart_upload() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);

        let part1 = Bytes::from("hello ");
        let part2 = Bytes::from("world");

        storage
            .write_part("bucket", "upload-1", 1, part1.clone())
            .await
            .unwrap_or_else(|e| panic!("write part 1 failed: {e}"));
        storage
            .write_part("bucket", "upload-1", 2, part2.clone())
            .await
            .unwrap_or_else(|e| panic!("write part 2 failed: {e}"));

        let (wr, part_md5s) = storage
            .complete_multipart("bucket", "upload-1", "assembled-key", "null", &[1, 2])
            .await
            .unwrap_or_else(|e| panic!("complete_multipart failed: {e}"));

        // Size should be the sum of parts.
        assert_eq!(wr.size, (part1.len() + part2.len()) as u64);

        // ETag should be a composite (contains "-2").
        assert!(
            wr.etag.contains("-2"),
            "expected composite ETag, got {}",
            wr.etag
        );

        // Part MD5s should have 2 entries.
        assert_eq!(part_md5s.len(), 2);
        assert_eq!(part_md5s[0], checksums::compute_md5(&part1));
        assert_eq!(part_md5s[1], checksums::compute_md5(&part2));

        // The assembled object should be readable.
        let data = storage
            .read_object("bucket", "assembled-key", "null", None)
            .await
            .unwrap_or_else(|e| panic!("read assembled object failed: {e}"));
        assert_eq!(data.as_ref(), b"hello world");

        // Parts should have been cleaned up.
        let part_read = storage.read_part("bucket", "upload-1", 1).await;
        assert!(
            matches!(part_read, Err(S3ServiceError::InvalidPart)),
            "parts should be cleaned up after complete"
        );
    }

    #[tokio::test]
    async fn test_should_return_error_on_complete_with_missing_part() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        storage
            .write_part("bucket", "upload-1", 1, Bytes::from("data"))
            .await
            .unwrap_or_else(|e| panic!("write part failed: {e}"));

        // Part 2 was never uploaded.
        let result = storage
            .complete_multipart("bucket", "upload-1", "key", "null", &[1, 2])
            .await;
        assert!(matches!(result, Err(S3ServiceError::InvalidPart)));
    }

    #[tokio::test]
    async fn test_should_abort_multipart() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        storage
            .write_part("bucket", "upload-1", 1, Bytes::from("a"))
            .await
            .unwrap_or_else(|e| panic!("write part 1 failed: {e}"));
        storage
            .write_part("bucket", "upload-1", 2, Bytes::from("b"))
            .await
            .unwrap_or_else(|e| panic!("write part 2 failed: {e}"));

        // Also write a part for a different upload to verify isolation.
        storage
            .write_part("bucket", "upload-2", 1, Bytes::from("c"))
            .await
            .unwrap_or_else(|e| panic!("write part for upload-2 failed: {e}"));

        storage.abort_multipart("bucket", "upload-1");

        // upload-1 parts should be gone.
        assert!(matches!(
            storage.read_part("bucket", "upload-1", 1).await,
            Err(S3ServiceError::InvalidPart)
        ));
        assert!(matches!(
            storage.read_part("bucket", "upload-1", 2).await,
            Err(S3ServiceError::InvalidPart)
        ));

        // upload-2 part should still exist.
        let data = storage
            .read_part("bucket", "upload-2", 1)
            .await
            .unwrap_or_else(|e| panic!("read part for upload-2 failed: {e}"));
        assert_eq!(data.as_ref(), b"c");
    }

    // -----------------------------------------------------------------------
    // Delete bucket data
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_delete_bucket_data() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        storage
            .write_object("target", "obj1", "null", Bytes::from("a"))
            .await
            .unwrap_or_else(|e| panic!("write obj1 failed: {e}"));
        storage
            .write_object("target", "obj2", "null", Bytes::from("b"))
            .await
            .unwrap_or_else(|e| panic!("write obj2 failed: {e}"));
        storage
            .write_part("target", "upload-1", 1, Bytes::from("p"))
            .await
            .unwrap_or_else(|e| panic!("write part failed: {e}"));

        // Also write to a different bucket.
        storage
            .write_object("other", "obj3", "null", Bytes::from("c"))
            .await
            .unwrap_or_else(|e| panic!("write obj3 failed: {e}"));

        storage.delete_bucket_data("target");

        // Target bucket data should be gone.
        assert!(matches!(
            storage.read_object("target", "obj1", "null", None).await,
            Err(S3ServiceError::NoSuchKey { .. })
        ));
        assert!(matches!(
            storage.read_object("target", "obj2", "null", None).await,
            Err(S3ServiceError::NoSuchKey { .. })
        ));
        assert!(matches!(
            storage.read_part("target", "upload-1", 1).await,
            Err(S3ServiceError::InvalidPart)
        ));

        // Other bucket should be untouched.
        let data = storage
            .read_object("other", "obj3", "null", None)
            .await
            .unwrap_or_else(|e| panic!("read obj3 failed: {e}"));
        assert_eq!(data.as_ref(), b"c");
    }

    // -----------------------------------------------------------------------
    // Reset
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_reset_all_storage() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        storage
            .write_object("b1", "k1", "null", Bytes::from("data1"))
            .await
            .unwrap_or_else(|e| panic!("write1 failed: {e}"));
        storage
            .write_object("b2", "k2", "null", Bytes::from("data2"))
            .await
            .unwrap_or_else(|e| panic!("write2 failed: {e}"));
        storage
            .write_part("b1", "upload", 1, Bytes::from("part"))
            .await
            .unwrap_or_else(|e| panic!("write part failed: {e}"));

        storage.reset();

        assert!(matches!(
            storage.read_object("b1", "k1", "null", None).await,
            Err(S3ServiceError::NoSuchKey { .. })
        ));
        assert!(matches!(
            storage.read_object("b2", "k2", "null", None).await,
            Err(S3ServiceError::NoSuchKey { .. })
        ));
        assert!(matches!(
            storage.read_part("b1", "upload", 1).await,
            Err(S3ServiceError::InvalidPart)
        ));
    }

    // -----------------------------------------------------------------------
    // Default and Debug impls
    // -----------------------------------------------------------------------

    #[test]
    fn test_should_create_default_storage() {
        let storage = InMemoryStorage::default();
        assert_eq!(
            InMemoryStorage::default_max_memory_size(),
            DEFAULT_MAX_MEMORY_SIZE
        );
        let debug_str = format!("{storage:?}");
        assert!(debug_str.contains("InMemoryStorage"));
    }

    // -----------------------------------------------------------------------
    // On-disk cleanup on overwrite
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_clean_up_on_overwrite() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let data1 = large_data();

        storage
            .write_object("bucket", "key", "null", data1)
            .await
            .unwrap_or_else(|e| panic!("write1 failed: {e}"));

        // Overwrite with new data. The old temp file should be cleaned up
        // via Drop when the DashMap entry is replaced.
        let data2 = Bytes::from("small");
        storage
            .write_object("bucket", "key", "null", data2.clone())
            .await
            .unwrap_or_else(|e| panic!("write2 failed: {e}"));

        let read = storage
            .read_object("bucket", "key", "null", None)
            .await
            .unwrap_or_else(|e| panic!("read failed: {e}"));
        assert_eq!(read, data2);
    }

    // -----------------------------------------------------------------------
    // Large part spillover
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_write_and_read_large_part_on_disk() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let data = large_data();

        let wr = storage
            .write_part("bucket", "upload-big", 1, data.clone())
            .await
            .unwrap_or_else(|e| panic!("write_part failed: {e}"));
        assert_eq!(wr.size, data.len() as u64);

        let read = storage
            .read_part("bucket", "upload-big", 1)
            .await
            .unwrap_or_else(|e| panic!("read_part failed: {e}"));
        assert_eq!(read, data);
    }

    // -----------------------------------------------------------------------
    // Large on-disk object read completeness
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_read_all_bytes_from_large_on_disk_object() {
        // Use a 1 MiB object with a 64-byte threshold to force disk spillover.
        // This verifies that read_all returns the complete data rather than
        // only the bytes returned by a single read syscall.
        const SIZE: usize = 1024 * 1024;
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let data = Bytes::from(vec![0x42_u8; SIZE]);

        storage
            .write_object("bucket", "big-obj", "null", data.clone())
            .await
            .unwrap_or_else(|e| panic!("write failed: {e}"));

        let read_data = storage
            .read_object("bucket", "big-obj", "null", None)
            .await
            .unwrap_or_else(|e| panic!("read failed: {e}"));

        assert_eq!(
            read_data.len(),
            SIZE,
            "expected {SIZE} bytes, got {}",
            read_data.len()
        );
        assert_eq!(read_data, data);
    }

    // -----------------------------------------------------------------------
    // Read nonexistent object
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_should_return_error_on_read_nonexistent_object() {
        let storage = InMemoryStorage::new(TEST_THRESHOLD);
        let result = storage.read_object("bucket", "ghost", "null", None).await;
        assert!(matches!(result, Err(S3ServiceError::NoSuchKey { .. })));
    }
}
