//! Cancellation-safe admission and fine-grained concurrency control for
//! DynamoDB provider operations.
//!
//! - [`RequestTracker`] tracks active operations and ensures graceful shutdown draining via a
//!   semaphore permit that stays alive for the operation lifetime.
//! - [`OperationGuard`] holds a shared `RwLockReadGuard` on the service-wide `operation_gate`,
//!   allowing concurrent reads and writes across keys while `snapshot`, `reset`, and `quiesce`
//!   acquire the exclusive write lock.
//! - [`KeyLockStripes`] provides deadlock-free per-key serialization for single and multi-key
//!   mutations by acquiring deduplicated stripes in strict ascending order.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::panicking,
};

use parking_lot::{Mutex, MutexGuard, RwLockReadGuard};
use rustack_dynamodb_model::error::{DynamoDBError, DynamoDBErrorCode};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::storage::PrimaryKey;

const REQUEST_CAPACITY: usize = 512;
const KEY_LOCK_STRIPES: usize = 2048;

/// Striped lock table providing fine-grained, deadlock-free serialization for
/// single-key writes and multi-key transactions.
#[derive(Debug)]
pub(crate) struct KeyLockStripes {
    stripes: Box<[Mutex<()>]>,
}

impl Default for KeyLockStripes {
    fn default() -> Self {
        let mut stripes = Vec::with_capacity(KEY_LOCK_STRIPES);
        for _ in 0..KEY_LOCK_STRIPES {
            stripes.push(Mutex::new(()));
        }
        Self {
            stripes: stripes.into_boxed_slice(),
        }
    }
}

impl KeyLockStripes {
    fn stripe_index(table_name: &str, key: &PrimaryKey) -> usize {
        let mut hasher = DefaultHasher::new();
        table_name.hash(&mut hasher);
        key.hash(&mut hasher);
        #[allow(clippy::cast_possible_truncation)]
        let idx = (hasher.finish() as usize) % KEY_LOCK_STRIPES;
        idx
    }

    /// Acquire the stripe lock for a single `(table_name, primary_key)`.
    pub(crate) fn lock_one(&self, table_name: &str, key: &PrimaryKey) -> MutexGuard<'_, ()> {
        let idx = Self::stripe_index(table_name, key);
        self.stripes[idx].lock()
    }

    /// Acquire deduplicated stripe locks in strict ascending index order so
    /// concurrent multi-key transactions can never deadlock.
    pub(crate) fn lock_many<'a>(
        &self,
        keys: impl IntoIterator<Item = (&'a str, &'a PrimaryKey)>,
    ) -> Vec<MutexGuard<'_, ()>> {
        let mut indices: Vec<usize> = keys
            .into_iter()
            .map(|(table_name, pk)| Self::stripe_index(table_name, pk))
            .collect();
        indices.sort_unstable();
        indices.dedup();
        indices
            .into_iter()
            .map(|idx| self.stripes[idx].lock())
            .collect()
    }
}

#[derive(Debug)]
pub(crate) struct RequestTracker {
    permits: Arc<Semaphore>,
    wake: Arc<Notify>,
    failed: AtomicBool,
}
impl Default for RequestTracker {
    fn default() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(REQUEST_CAPACITY)),
            wake: Arc::new(Notify::new()),
            failed: AtomicBool::new(false),
        }
    }
}
impl RequestTracker {
    pub fn is_ready(&self) -> bool {
        !self.permits.is_closed()
    }
    pub fn ensure_healthy(&self) -> Result<(), DynamoDBError> {
        if self.failed.load(Ordering::Acquire) {
            Err(DynamoDBError::internal_error("DynamoDB operation panicked"))
        } else {
            Ok(())
        }
    }
    pub fn guard<'a>(
        &'a self,
        guard: RwLockReadGuard<'a, ()>,
    ) -> Result<OperationGuard<'a>, DynamoDBError> {
        self.ensure_open()?;
        Ok(OperationGuard {
            _guard: guard,
            tracker: self,
        })
    }
    pub fn admit(&self) -> Result<RequestPermit, DynamoDBError> {
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| Self::unavailable())?;
        Ok(RequestPermit {
            permit: Some(permit),
            wake: Arc::clone(&self.wake),
        })
    }
    pub fn ensure_open(&self) -> Result<(), DynamoDBError> {
        if self.permits.is_closed() {
            Err(Self::unavailable())
        } else {
            Ok(())
        }
    }
    fn unavailable() -> DynamoDBError {
        DynamoDBError::with_message(
            DynamoDBErrorCode::RequestLimitExceeded,
            "DynamoDB is full or quiescing",
        )
    }
    pub async fn quiesce(&self) {
        self.permits.close();
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.permits.available_permits() == REQUEST_CAPACITY {
                return;
            }
            notified.await;
        }
    }
}

pub(crate) struct OperationGuard<'a> {
    _guard: RwLockReadGuard<'a, ()>,
    tracker: &'a RequestTracker,
}
impl Drop for OperationGuard<'_> {
    fn drop(&mut self) {
        if panicking() {
            self.tracker.failed.store(true, Ordering::Release);
            self.tracker.permits.close();
        }
    }
}

pub(crate) struct RequestPermit {
    permit: Option<OwnedSemaphorePermit>,
    wake: Arc<Notify>,
}
impl Drop for RequestPermit {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.wake.notify_waiters();
    }
}
