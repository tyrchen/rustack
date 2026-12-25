//! Anomaly detector metadata storage (no model training).

use dashmap::DashMap;
use rustack_cloudwatch_model::types::AnomalyDetector;

/// Anomaly detector store (metadata only).
#[derive(Debug, Default)]
pub struct AnomalyStore {
    detectors: DashMap<String, AnomalyDetector>,
}

impl AnomalyStore {
    /// Create a new anomaly store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            detectors: DashMap::new(),
        }
    }

    /// Clear all stored anomaly detectors.
    pub fn clear(&self) {
        self.detectors.clear();
    }

    /// Generate a deterministic key for an anomaly detector.
    fn make_key(detector: &AnomalyDetector) -> String {
        if let Some(ref single) = detector.single_metric_anomaly_detector {
            let mut dims: Vec<String> = single
                .dimensions
                .iter()
                .map(|dim| format!("{}={}", dim.name, dim.value))
                .collect();
            dims.sort();
            format!(
                "{}/{}/{}/{}",
                single.namespace.as_deref().unwrap_or(""),
                single.metric_name.as_deref().unwrap_or(""),
                single.stat.as_deref().unwrap_or(""),
                dims.join(","),
            )
        } else if detector.namespace.is_some()
            || detector.metric_name.is_some()
            || detector.stat.is_some()
        {
            let mut dims: Vec<String> = detector
                .dimensions
                .iter()
                .map(|dim| format!("{}={}", dim.name, dim.value))
                .collect();
            dims.sort();
            format!(
                "{}/{}/{}/{}",
                detector.namespace.as_deref().unwrap_or(""),
                detector.metric_name.as_deref().unwrap_or(""),
                detector.stat.as_deref().unwrap_or(""),
                dims.join(","),
            )
        } else {
            uuid::Uuid::new_v4().to_string()
        }
    }

    /// Store an anomaly detector.
    pub fn put(&self, detector: AnomalyDetector) {
        let key = Self::make_key(&detector);
        self.detectors.insert(key, detector);
    }

    /// Delete an anomaly detector.
    #[must_use]
    pub fn delete(&self, detector: &AnomalyDetector) -> bool {
        let key = Self::make_key(detector);
        self.detectors.remove(&key).is_some()
    }

    /// List all anomaly detectors.
    #[must_use]
    pub fn list(&self) -> Vec<AnomalyDetector> {
        self.detectors.iter().map(|e| e.value().clone()).collect()
    }
}
