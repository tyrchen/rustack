//! S3 Bucket Event Notification matching and dispatch (`s3:ObjectCreated:*`,
//! `s3:ObjectRemoved:*`, prefix/suffix key filters).

use std::fmt::Debug;

use rustack_s3_model::types::{FilterRuleName, NotificationConfiguration};

/// Target destination for an S3 bucket notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3NotificationTarget {
    /// SQS queue ARN.
    Queue(String),
    /// SNS topic ARN.
    Topic(String),
    /// Lambda function ARN.
    Lambda(String),
    /// Default EventBridge bus (`EventBridgeConfiguration`).
    EventBridge,
}

/// Structured S3 object event emitted after a mutating operation commits.
#[derive(Debug, Clone)]
pub struct S3NotificationEvent {
    /// AWS event name (e.g., `"s3:ObjectCreated:Put"`, `"s3:ObjectRemoved:Delete"`).
    pub event_name: &'static str,
    /// Bucket name.
    pub bucket: String,
    /// Object key.
    pub key: String,
    /// Object size in bytes (`0` for delete events).
    pub size: u64,
    /// Optional ETag (unquoted or quoted).
    pub etag: Option<String>,
    /// Optional version ID (`None` for unversioned `"null"`).
    pub version_id: Option<String>,
    /// AWS region.
    pub region: String,
    /// RFC 3339 event timestamp (from `SimClock`).
    pub event_time: String,
}

impl S3NotificationEvent {
    /// Render the standard AWS S3 Event Notification JSON envelope (`{"Records":[...]}`).
    #[must_use]
    pub fn to_s3_event_json(&self) -> String {
        let mut obj = serde_json::json!({
            "key": self.key,
            "size": self.size,
        });
        if let Some(ref etag) = self.etag {
            obj["eTag"] = serde_json::Value::String(etag.trim_matches('"').to_owned());
        }
        if let Some(ref vid) = self.version_id {
            obj["versionId"] = serde_json::Value::String(vid.clone());
        }
        let envelope = serde_json::json!({
            "Records": [{
                "eventVersion": "2.1",
                "eventSource": "aws:s3",
                "awsRegion": self.region,
                "eventTime": self.event_time,
                "eventName": self.event_name.strip_prefix("s3:").unwrap_or(self.event_name),
                "s3": {
                    "s3SchemaVersion": "1.0",
                    "bucket": {
                        "name": self.bucket,
                        "arn": format!("arn:aws:s3:::{}", self.bucket),
                    },
                    "object": obj,
                }
            }]
        });
        envelope.to_string()
    }
}

/// Pluggable sink owned by the server binary to deliver S3 notifications to
/// SQS, SNS, Lambda, and EventBridge without introducing core-to-core cycles.
pub trait S3EventSink: Send + Sync + Debug {
    /// Deliver one matched notification event asynchronously.
    fn emit(&self, target: S3NotificationTarget, event: S3NotificationEvent);
}

/// Default no-op sink when cross-service delivery is not wired.
#[derive(Debug, Default)]
pub struct NoopS3EventSink;

impl S3EventSink for NoopS3EventSink {
    fn emit(&self, _target: S3NotificationTarget, _event: S3NotificationEvent) {}
}

/// Evaluate a bucket's [`NotificationConfiguration`] and emit all matching targets.
pub fn dispatch_notifications(
    sink: &dyn S3EventSink,
    config: &NotificationConfiguration,
    event: &S3NotificationEvent,
) {
    if config.event_bridge_configuration.is_some() {
        sink.emit(S3NotificationTarget::EventBridge, event.clone());
    }

    for q in &config.queue_configurations {
        if events_match(&q.events, event.event_name)
            && filter_matches(q.filter.as_ref(), &event.key)
        {
            sink.emit(
                S3NotificationTarget::Queue(q.queue_arn.clone()),
                event.clone(),
            );
        }
    }

    for t in &config.topic_configurations {
        if events_match(&t.events, event.event_name)
            && filter_matches(t.filter.as_ref(), &event.key)
        {
            sink.emit(
                S3NotificationTarget::Topic(t.topic_arn.clone()),
                event.clone(),
            );
        }
    }

    for l in &config.lambda_function_configurations {
        if events_match(&l.events, event.event_name)
            && filter_matches(l.filter.as_ref(), &event.key)
        {
            sink.emit(
                S3NotificationTarget::Lambda(l.lambda_function_arn.clone()),
                event.clone(),
            );
        }
    }
}

fn events_match(configured: &[rustack_s3_model::types::Event], actual: &str) -> bool {
    configured.iter().any(|ev| {
        let pat = ev.as_str();
        if pat == actual {
            return true;
        }
        if let Some(prefix) = pat.strip_suffix('*') {
            return actual.starts_with(prefix);
        }
        false
    })
}

fn filter_matches(
    filter: Option<&rustack_s3_model::types::NotificationConfigurationFilter>,
    key: &str,
) -> bool {
    let Some(key_filter) = filter.and_then(|f| f.key.as_ref()) else {
        return true;
    };
    for rule in &key_filter.filter_rules {
        let Some(ref val) = rule.value else {
            continue;
        };
        match rule.name {
            Some(FilterRuleName::Prefix) if !key.starts_with(val.as_str()) => return false,
            Some(FilterRuleName::Suffix) if !key.ends_with(val.as_str()) => return false,
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rustack_s3_model::types::{
        Event, EventBridgeConfiguration, FilterRule, NotificationConfigurationFilter,
        QueueConfiguration, S3KeyFilter,
    };

    use super::*;

    #[derive(Debug, Default)]
    struct CaptureSink(Mutex<Vec<(S3NotificationTarget, String)>>);

    impl S3EventSink for CaptureSink {
        fn emit(&self, target: S3NotificationTarget, event: S3NotificationEvent) {
            self.0
                .lock()
                .unwrap()
                .push((target, event.to_s3_event_json()));
        }
    }

    #[test]
    fn test_should_match_wildcard_events_and_prefix_suffix_filters() {
        let sink = CaptureSink::default();
        let cfg = NotificationConfiguration {
            event_bridge_configuration: Some(EventBridgeConfiguration {}),
            queue_configurations: vec![QueueConfiguration {
                events: vec![Event::S3ObjectCreated],
                filter: Some(NotificationConfigurationFilter {
                    key: Some(S3KeyFilter {
                        filter_rules: vec![
                            FilterRule {
                                name: Some(FilterRuleName::Prefix),
                                value: Some("uploads/".to_owned()),
                            },
                            FilterRule {
                                name: Some(FilterRuleName::Suffix),
                                value: Some(".parquet".to_owned()),
                            },
                        ],
                    }),
                }),
                id: Some("q1".to_owned()),
                queue_arn: "arn:aws:sqs:us-east-1:000000000000:ingest".to_owned(),
            }],
            topic_configurations: Vec::new(),
            lambda_function_configurations: Vec::new(),
        };

        let matching = S3NotificationEvent {
            event_name: "s3:ObjectCreated:Put",
            bucket: "data".to_owned(),
            key: "uploads/part-01.parquet".to_owned(),
            size: 1024,
            etag: Some("\"abc\"".to_owned()),
            version_id: None,
            region: "us-east-1".to_owned(),
            event_time: "2026-12-25T00:00:00Z".to_owned(),
        };
        dispatch_notifications(&sink, &cfg, &matching);
        assert_eq!(sink.0.lock().unwrap().len(), 2);

        let non_matching = S3NotificationEvent {
            key: "uploads/readme.txt".to_owned(),
            ..matching
        };
        dispatch_notifications(&sink, &cfg, &non_matching);
        // Only EventBridge matches the .txt key; queue filter rejects it.
        assert_eq!(sink.0.lock().unwrap().len(), 3);
    }
}
