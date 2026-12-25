//! Background worker handles implementing [`rustack_core::BackgroundWorker`]
//! so shutdown and snapshot quiescence stop and join every background loop
//! uniformly.

#[cfg(any(feature = "dynamodb", feature = "events"))]
use std::{future::Future, pin::Pin, sync::Arc};

#[cfg(any(feature = "dynamodb", feature = "events"))]
use rustack_core::BackgroundWorker;
#[cfg(feature = "dynamodb")]
use tokio::runtime::Handle;

/// Background handle owning the DynamoDB TTL reaper task so shutdown and
/// snapshot quiescence always stop and join it cleanly.
#[cfg(feature = "dynamodb")]
pub(crate) struct TtlReaperHandle {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[cfg(feature = "dynamodb")]
impl TtlReaperHandle {
    /// Start the periodic TTL reaper if configured (`ttl_reap_interval_ms > 0`)
    /// and a Tokio runtime is active.
    pub(crate) fn start(
        provider: Arc<rustack_dynamodb_core::provider::RustackDynamoDB>,
    ) -> Option<Self> {
        let interval_ms = provider.config.ttl_reap_interval_ms;
        if interval_ms == 0 {
            return None;
        }
        let handle = Handle::try_current().ok()?;
        let (stop, mut rx) = tokio::sync::watch::channel(false);
        let task = handle.spawn(async move {
            const BATCH_PER_TABLE: usize = 512;
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(interval_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick so startup does not contend with snapshot restore.
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        // Drain bursts of expired TTL items in bounded micro-batches.
                        loop {
                            if *rx.borrow() {
                                return;
                            }
                            let p = Arc::clone(&provider);
                            let reaped = tokio::task::spawn_blocking(move || {
                                p.reap_expired_ttl_items(BATCH_PER_TABLE)
                            })
                            .await
                            .unwrap_or(0);
                            if reaped < BATCH_PER_TABLE {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    }
                }
            }
        });
        Some(Self {
            stop,
            task: tokio::sync::Mutex::new(Some(task)),
        })
    }

    /// Signal the reaper loop to exit and await its completion.
    pub(crate) async fn stop(&self) {
        let _ = self.stop.send(true);
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }
}

#[cfg(feature = "dynamodb")]
impl BackgroundWorker for TtlReaperHandle {
    fn name(&self) -> &'static str {
        "dynamodb-ttl-reaper"
    }

    fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(Self::stop(self))
    }
}

/// Owned handle to the background EventBridge `SimClock` rule scheduler.
#[cfg(feature = "events")]
pub(crate) struct EventSchedulerHandle {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[cfg(feature = "events")]
impl EventSchedulerHandle {
    /// Start polling scheduled EventBridge rules once per second against `SimClock`.
    pub(crate) fn start(events: Arc<rustack_events_core::provider::RustackEvents>) -> Option<Self> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let (stop, mut rx) = tokio::sync::watch::channel(false);
        let task = handle.spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        let now_ms = rustack_core::clock::global().now_millis();
                        let _ = events.fire_due_scheduled_rules(now_ms);
                    }
                }
            }
        });
        Some(Self {
            stop,
            task: tokio::sync::Mutex::new(Some(task)),
        })
    }

    /// Signal the scheduler loop to exit and await its completion.
    pub(crate) async fn stop(&self) {
        let _ = self.stop.send(true);
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }
}

#[cfg(feature = "events")]
impl BackgroundWorker for EventSchedulerHandle {
    fn name(&self) -> &'static str {
        "eventbridge-scheduler"
    }

    fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(Self::stop(self))
    }
}
