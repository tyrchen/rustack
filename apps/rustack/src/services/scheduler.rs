//! Amazon `EventBridge` Scheduler (`scheduler`) REST-JSON implementation driven
//! deterministically by [`rustack_core::clock::SimClock`].
//!
//! Supported operations:
//! - `POST /schedule-groups/{name}` (`CreateScheduleGroup`)
//! - `GET /schedule-groups/{name}` (`GetScheduleGroup`)
//! - `GET /schedule-groups` (`ListScheduleGroups`)
//! - `DELETE /schedule-groups/{name}` (`DeleteScheduleGroup`)
//! - `POST /schedules/{name}` (`CreateSchedule`)
//! - `GET /schedules/{name}` (`GetSchedule`)
//! - `PUT /schedules/{name}` (`UpdateSchedule`)
//! - `DELETE /schedules/{name}` (`DeleteSchedule`)
//! - `GET /schedules` (`ListSchedules`)
//!
//! Supports `at(YYYY-MM-DDTHH:MM:SS)`, `rate(N unit)`, and AWS `cron(...)`
//! expressions, `State = ENABLED | DISABLED`, `ActionAfterCompletion = NONE | DELETE`,
//! and direct in-process delivery to SQS, SNS, and EventBridge targets when
//! virtual time advances via `POST /_rustack/clock/advance`.

#[cfg(any(feature = "sqs", feature = "sns", feature = "events"))]
use std::sync::OnceLock;
use std::{collections::BTreeMap, convert::Infallible, future::Future, pin::Pin, sync::Arc};

use dashmap::DashMap;
use http::{Method, StatusCode, header::AUTHORIZATION};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{ServiceId, clock::global as sim_clock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

const MAX_SCHEDULER_BODY_BYTES: usize = 256 * 1024;
const DEFAULT_GROUP: &str = "default";

/// Target configuration attached to a schedule.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ScheduleTarget {
    pub(crate) arn: String,
    #[serde(default)]
    pub(crate) role_arn: String,
    #[serde(default)]
    pub(crate) input: Option<String>,
    #[serde(default)]
    pub(crate) dead_letter_config: Option<Value>,
}

/// Stored schedule group record.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ScheduleGroupRecord {
    name: String,
    arn: String,
    state: String,
    creation_date: i64,
    last_modification_date: i64,
}

/// Stored schedule record.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ScheduleRecord {
    name: String,
    group_name: String,
    arn: String,
    schedule_expression: String,
    schedule_expression_timezone: String,
    state: String,
    action_after_completion: String,
    description: String,
    flexible_time_window: Value,
    target: ScheduleTarget,
    creation_date: i64,
    last_modification_date: i64,
    #[serde(skip_serializing)]
    next_fire_ms: Option<i64>,
    #[serde(skip_serializing)]
    fire_count: u64,
}

/// Parsed schedule expression kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedSchedule {
    /// One-shot trigger at an exact UTC epoch timestamp (ms).
    At(i64),
    /// Fixed interval trigger in milliseconds.
    Rate(i64),
    /// 6-field AWS cron expression (minute, hour, dom, month, dow, year).
    Cron { minute: CronField, hour: CronField },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CronField {
    Any,
    Step(u32),
    Exact(u32),
}

impl CronField {
    fn parse(raw: &str, max: u32) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed == "*" || trimmed == "?" {
            return Ok(Self::Any);
        }
        if let Some(step) = trimmed.strip_prefix("*/") {
            let n: u32 = step
                .parse()
                .map_err(|_| format!("invalid cron step '{trimmed}'"))?;
            if n == 0 || n > max {
                return Err(format!("cron step out of range '{trimmed}'"));
            }
            return Ok(Self::Step(n));
        }
        let val: u32 = trimmed
            .parse()
            .map_err(|_| format!("unsupported cron field '{trimmed}'"))?;
        if val > max {
            return Err(format!("cron value out of range '{trimmed}'"));
        }
        Ok(Self::Exact(val))
    }

    const fn matches(self, val: u32) -> bool {
        match self {
            Self::Any => true,
            Self::Step(step) => val.is_multiple_of(step),
            Self::Exact(target) => val == target,
        }
    }
}

/// Stateful pure-Rust `EventBridge` Scheduler provider.
/// In-memory hot snapshot of EventBridge Scheduler state.
#[derive(Debug, Clone)]
pub(crate) struct SchedulerSnapshot {
    groups: Vec<(String, ScheduleGroupRecord)>,
    schedules: Vec<((String, String), ScheduleRecord)>,
}

pub(crate) struct RustackScheduler {
    region: String,
    account_id: String,
    groups: DashMap<String, ScheduleGroupRecord>,
    schedules: DashMap<(String, String), ScheduleRecord>,
    #[cfg(feature = "sqs")]
    sqs: OnceLock<Arc<rustack_sqs_core::provider::RustackSqs>>,
    #[cfg(feature = "sns")]
    sns: OnceLock<Arc<rustack_sns_core::provider::RustackSns>>,
    #[cfg(feature = "events")]
    events: OnceLock<Arc<rustack_events_core::provider::RustackEvents>>,
}

impl std::fmt::Debug for RustackScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustackScheduler")
            .field("region", &self.region)
            .field("groups", &self.groups.len())
            .field("schedules", &self.schedules.len())
            .finish_non_exhaustive()
    }
}

impl RustackScheduler {
    /// Create a new Scheduler provider with the pre-seeded `"default"` schedule group.
    pub(crate) fn new(region: String, account_id: String) -> Self {
        let provider = Self {
            region,
            account_id,
            groups: DashMap::new(),
            schedules: DashMap::new(),
            #[cfg(feature = "sqs")]
            sqs: OnceLock::new(),
            #[cfg(feature = "sns")]
            sns: OnceLock::new(),
            #[cfg(feature = "events")]
            events: OnceLock::new(),
        };
        provider.seed_default_group();
        provider
    }

    #[cfg(feature = "sqs")]
    pub(crate) fn attach_sqs(&self, sqs: Arc<rustack_sqs_core::provider::RustackSqs>) {
        let _ = self.sqs.set(sqs);
    }

    #[cfg(feature = "sns")]
    pub(crate) fn attach_sns(&self, sns: Arc<rustack_sns_core::provider::RustackSns>) {
        let _ = self.sns.set(sns);
    }

    #[cfg(feature = "events")]
    pub(crate) fn attach_events(&self, events: Arc<rustack_events_core::provider::RustackEvents>) {
        let _ = self.events.set(events);
    }

    /// Clear all schedules and custom schedule groups, re-seeding `"default"`.
    pub(crate) fn reset(&self) {
        self.schedules.clear();
        self.groups.clear();
        self.seed_default_group();
    }

    pub(crate) fn export_snapshot(&self) -> SchedulerSnapshot {
        SchedulerSnapshot {
            groups: self
                .groups
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            schedules: self
                .schedules
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: SchedulerSnapshot) {
        self.schedules.clear();
        self.groups.clear();
        for (k, v) in snapshot.groups {
            self.groups.insert(k, v);
        }
        for (k, v) in snapshot.schedules {
            self.schedules.insert(k, v);
        }
    }

    fn seed_default_group(&self) {
        let now = sim_clock().now_secs();
        self.groups.insert(
            DEFAULT_GROUP.to_owned(),
            ScheduleGroupRecord {
                name: DEFAULT_GROUP.to_owned(),
                arn: format!(
                    "arn:aws:scheduler:{}:{}:schedule-group/{DEFAULT_GROUP}",
                    self.region, self.account_id
                ),
                state: "ACTIVE".to_owned(),
                creation_date: now,
                last_modification_date: now,
            },
        );
    }

    /// Deterministically fire every due `ENABLED` schedule whose `next_fire_ms <= now_ms`.
    ///
    /// Delivers payloads synchronously in-process to local SQS / SNS / EventBridge
    /// targets so callers observe delivered events immediately after advancing `SimClock`.
    pub(crate) async fn fire_due_schedules(&self, now_ms: i64) -> usize {
        let mut to_deliver: Vec<(ScheduleTarget, String)> = Vec::new();
        let mut to_delete: Vec<(String, String)> = Vec::new();

        for mut entry in self.schedules.iter_mut() {
            let sched = entry.value_mut();
            if sched.state != "ENABLED" {
                continue;
            }
            let Some(due_ms) = sched.next_fire_ms else {
                continue;
            };
            if due_ms > now_ms {
                continue;
            }
            let Ok(parsed) = parse_schedule_expression(&sched.schedule_expression) else {
                continue;
            };

            let payload = sched.target.input.clone().unwrap_or_else(|| {
                json!({
                    "source": "aws.scheduler",
                    "scheduleName": sched.name,
                    "groupName": sched.group_name,
                    "scheduledTimeMs": due_ms,
                })
                .to_string()
            });

            match parsed {
                ParsedSchedule::At(_) => {
                    to_deliver.push((sched.target.clone(), payload));
                    sched.fire_count = sched.fire_count.saturating_add(1);
                    sched.next_fire_ms = None;
                    if sched.action_after_completion.eq_ignore_ascii_case("DELETE") {
                        to_delete.push(entry.key().clone());
                    }
                }
                ParsedSchedule::Rate(interval_ms) => {
                    // Cap single advance burst to 100 fires per schedule to prevent runaway loops.
                    let mut next = due_ms;
                    let mut fires = 0usize;
                    while next <= now_ms && fires < 100 {
                        to_deliver.push((sched.target.clone(), payload.clone()));
                        sched.fire_count = sched.fire_count.saturating_add(1);
                        next = next.saturating_add(interval_ms);
                        fires += 1;
                    }
                    sched.next_fire_ms = Some(next);
                }
                ParsedSchedule::Cron { minute, hour } => {
                    to_deliver.push((sched.target.clone(), payload));
                    sched.fire_count = sched.fire_count.saturating_add(1);
                    sched.next_fire_ms = next_cron_match_ms(now_ms, minute, hour);
                }
            }
        }

        for key in to_delete {
            self.schedules.remove(&key);
        }

        let fired = to_deliver.len();
        for (target, payload) in to_deliver {
            self.deliver_target(&target, &payload).await;
        }
        fired
    }

    #[cfg_attr(
        not(any(feature = "sqs", feature = "sns")),
        allow(clippy::unused_async)
    )]
    #[cfg_attr(
        not(any(feature = "sqs", feature = "sns", feature = "events")),
        allow(clippy::unused_self)
    )]
    async fn deliver_target(&self, target: &ScheduleTarget, payload: &str) {
        let arn = target.arn.as_str();
        #[cfg(feature = "sqs")]
        if arn.starts_with("arn:aws:sqs:")
            && let Some(sqs) = self.sqs.get()
            && let Ok(queue_url) = sqs.queue_url_for_arn(arn)
        {
            let _ = sqs
                .send_message(rustack_sqs_model::input::SendMessageInput {
                    queue_url,
                    message_body: payload.to_owned(),
                    ..Default::default()
                })
                .await;
            return;
        }
        #[cfg(feature = "sns")]
        if arn.starts_with("arn:aws:sns:")
            && let Some(sns) = self.sns.get()
        {
            let _ = sns
                .publish(rustack_sns_model::input::PublishInput {
                    topic_arn: Some(arn.to_owned()),
                    message: payload.to_owned(),
                    ..Default::default()
                })
                .await;
            return;
        }
        #[cfg(feature = "events")]
        if arn.starts_with("arn:aws:events:")
            && let Some(events) = self.events.get()
        {
            let bus_name = arn
                .rsplit_once('/')
                .map_or("default", |(_, tail)| tail)
                .to_owned();
            let _ = events.handle_put_events(&rustack_events_model::input::PutEventsInput {
                entries: vec![rustack_events_model::input::PutEventsRequestEntry {
                    event_bus_name: Some(bus_name),
                    source: Some("aws.scheduler".to_owned()),
                    detail_type: Some("Scheduled Event".to_owned()),
                    detail: Some(payload.to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            });
            return;
        }
        let _ = (arn, payload);
    }

    fn handle_request(
        &self,
        method: &Method,
        path: &str,
        query: &BTreeMap<String, String>,
        body: &Value,
    ) -> (StatusCode, Value) {
        let trimmed = path.trim_matches('/');
        let mut segments = trimmed.split('/');
        let Some(root) = segments.next() else {
            return err_json(StatusCode::NOT_FOUND, "Not found");
        };
        let name = segments.next().filter(|s| !s.is_empty());
        if segments.next().is_some() {
            return err_json(StatusCode::NOT_FOUND, "Unknown Scheduler path");
        }

        match (root, name, method) {
            ("schedule-groups", None, &Method::GET) => self.list_groups(query),
            ("schedule-groups", Some(g), &Method::POST) => self.create_group(g),
            ("schedule-groups", Some(g), &Method::GET) => self.get_group(g),
            ("schedule-groups", Some(g), &Method::DELETE) => self.delete_group(g),
            ("schedules", None, &Method::GET) => self.list_schedules(query),
            ("schedules", Some(n), &Method::POST) => self.create_schedule(n, body),
            ("schedules", Some(n), &Method::GET) => self.get_schedule(n, query),
            ("schedules", Some(n), &Method::PUT) => self.update_schedule(n, body),
            ("schedules", Some(n), &Method::DELETE) => self.delete_schedule(n, query),
            _ => err_json(
                StatusCode::METHOD_NOT_ALLOWED,
                "Unsupported Scheduler method",
            ),
        }
    }

    fn create_group(&self, name: &str) -> (StatusCode, Value) {
        if self.groups.contains_key(name) {
            return err_json(
                StatusCode::CONFLICT,
                &format!("Schedule group '{name}' already exists"),
            );
        }
        let now = sim_clock().now_secs();
        let arn = format!(
            "arn:aws:scheduler:{}:{}:schedule-group/{name}",
            self.region, self.account_id
        );
        self.groups.insert(
            name.to_owned(),
            ScheduleGroupRecord {
                name: name.to_owned(),
                arn: arn.clone(),
                state: "ACTIVE".to_owned(),
                creation_date: now,
                last_modification_date: now,
            },
        );
        (StatusCode::OK, json!({ "ScheduleGroupArn": arn }))
    }

    fn get_group(&self, name: &str) -> (StatusCode, Value) {
        self.groups.get(name).map_or_else(
            || {
                err_json(
                    StatusCode::NOT_FOUND,
                    &format!("Schedule group '{name}' not found"),
                )
            },
            |entry| (StatusCode::OK, json!(entry.value())),
        )
    }

    fn list_groups(&self, query: &BTreeMap<String, String>) -> (StatusCode, Value) {
        let prefix = query.get("NamePrefix").map(String::as_str);
        let groups: Vec<ScheduleGroupRecord> = self
            .groups
            .iter()
            .filter(|e| prefix.is_none_or(|p| e.key().starts_with(p)))
            .map(|e| e.value().clone())
            .collect();
        (StatusCode::OK, json!({ "ScheduleGroups": groups }))
    }

    fn delete_group(&self, name: &str) -> (StatusCode, Value) {
        if name == DEFAULT_GROUP {
            return err_json(
                StatusCode::BAD_REQUEST,
                "Cannot delete default schedule group",
            );
        }
        if self.groups.remove(name).is_none() {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("Schedule group '{name}' not found"),
            );
        }
        self.schedules.retain(|(g, _), _| g != name);
        (StatusCode::OK, json!({}))
    }

    fn create_schedule(&self, name: &str, body: &Value) -> (StatusCode, Value) {
        let group = body
            .get("GroupName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GROUP)
            .to_owned();
        if !self.groups.contains_key(&group) {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("Schedule group '{group}' not found"),
            );
        }
        let key = (group.clone(), name.to_owned());
        if self.schedules.contains_key(&key) {
            return err_json(
                StatusCode::CONFLICT,
                &format!("Schedule '{name}' already exists in group '{group}'"),
            );
        }
        let Some(expr) = body.get("ScheduleExpression").and_then(Value::as_str) else {
            return err_json(StatusCode::BAD_REQUEST, "ScheduleExpression is required");
        };
        let parsed = match parse_schedule_expression(expr) {
            Ok(p) => p,
            Err(msg) => return err_json(StatusCode::BAD_REQUEST, &msg),
        };
        let target: ScheduleTarget = match body
            .get("Target")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
        {
            Some(t) => t,
            None => return err_json(StatusCode::BAD_REQUEST, "Valid Target with Arn is required"),
        };
        let now_ms = sim_clock().now_millis();
        let now_secs = now_ms / 1_000;
        let next_fire_ms = compute_initial_fire_ms(parsed, now_ms);
        let arn = format!(
            "arn:aws:scheduler:{}:{}:schedule/{group}/{name}",
            self.region, self.account_id
        );
        let record = ScheduleRecord {
            name: name.to_owned(),
            group_name: group,
            arn: arn.clone(),
            schedule_expression: expr.to_owned(),
            schedule_expression_timezone: body
                .get("ScheduleExpressionTimezone")
                .and_then(Value::as_str)
                .unwrap_or("UTC")
                .to_owned(),
            state: body
                .get("State")
                .and_then(Value::as_str)
                .unwrap_or("ENABLED")
                .to_owned(),
            action_after_completion: body
                .get("ActionAfterCompletion")
                .and_then(Value::as_str)
                .unwrap_or("NONE")
                .to_owned(),
            description: body
                .get("Description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            flexible_time_window: body
                .get("FlexibleTimeWindow")
                .cloned()
                .unwrap_or_else(|| json!({ "Mode": "OFF" })),
            target,
            creation_date: now_secs,
            last_modification_date: now_secs,
            next_fire_ms,
            fire_count: 0,
        };
        self.schedules.insert(key, record);
        (StatusCode::OK, json!({ "ScheduleArn": arn }))
    }

    fn get_schedule(&self, name: &str, query: &BTreeMap<String, String>) -> (StatusCode, Value) {
        let group = query
            .get("groupName")
            .or_else(|| query.get("GroupName"))
            .map_or(DEFAULT_GROUP, String::as_str);
        self.schedules
            .get(&(group.to_owned(), name.to_owned()))
            .map_or_else(
                || {
                    err_json(
                        StatusCode::NOT_FOUND,
                        &format!("Schedule '{name}' not found"),
                    )
                },
                |entry| (StatusCode::OK, json!(entry.value())),
            )
    }

    fn update_schedule(&self, name: &str, body: &Value) -> (StatusCode, Value) {
        let group = body
            .get("GroupName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GROUP)
            .to_owned();
        let Some(mut entry) = self.schedules.get_mut(&(group, name.to_owned())) else {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("Schedule '{name}' not found"),
            );
        };
        if let Some(expr) = body.get("ScheduleExpression").and_then(Value::as_str) {
            let parsed = match parse_schedule_expression(expr) {
                Ok(p) => p,
                Err(msg) => return err_json(StatusCode::BAD_REQUEST, &msg),
            };
            expr.clone_into(&mut entry.schedule_expression);
            entry.next_fire_ms = compute_initial_fire_ms(parsed, sim_clock().now_millis());
        }
        if let Some(state) = body.get("State").and_then(Value::as_str) {
            state.clone_into(&mut entry.state);
        }
        if let Some(action) = body.get("ActionAfterCompletion").and_then(Value::as_str) {
            action.clone_into(&mut entry.action_after_completion);
        }
        if let Some(desc) = body.get("Description").and_then(Value::as_str) {
            desc.clone_into(&mut entry.description);
        }
        if let Some(target_val) = body.get("Target")
            && let Ok(parsed_target) = serde_json::from_value(target_val.clone())
        {
            entry.target = parsed_target;
        }
        entry.last_modification_date = sim_clock().now_secs();
        (StatusCode::OK, json!({ "ScheduleArn": entry.arn }))
    }

    fn delete_schedule(&self, name: &str, query: &BTreeMap<String, String>) -> (StatusCode, Value) {
        let group = query
            .get("groupName")
            .or_else(|| query.get("GroupName"))
            .map_or(DEFAULT_GROUP, String::as_str);
        if self
            .schedules
            .remove(&(group.to_owned(), name.to_owned()))
            .is_none()
        {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("Schedule '{name}' not found"),
            );
        }
        (StatusCode::OK, json!({}))
    }

    fn list_schedules(&self, query: &BTreeMap<String, String>) -> (StatusCode, Value) {
        let group_filter = query
            .get("ScheduleGroup")
            .or_else(|| query.get("GroupName"))
            .map(String::as_str);
        let prefix = query.get("NamePrefix").map(String::as_str);
        let state_filter = query.get("State").map(String::as_str);

        let items: Vec<Value> = self
            .schedules
            .iter()
            .filter(|e| group_filter.is_none_or(|g| e.value().group_name == g))
            .filter(|e| prefix.is_none_or(|p| e.value().name.starts_with(p)))
            .filter(|e| state_filter.is_none_or(|s| e.value().state == s))
            .map(|e| {
                let s = e.value();
                json!({
                    "Arn": s.arn,
                    "Name": s.name,
                    "GroupName": s.group_name,
                    "State": s.state,
                    "CreationDate": s.creation_date,
                    "LastModificationDate": s.last_modification_date,
                    "Target": { "Arn": s.target.arn },
                })
            })
            .collect();
        (StatusCode::OK, json!({ "Schedules": items }))
    }
}

fn parse_schedule_expression(expr: &str) -> Result<ParsedSchedule, String> {
    let trimmed = expr.trim();
    if let Some(inner) = trimmed
        .strip_prefix("at(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let ts_ms = parse_iso8601_utc_ms(inner.trim())?;
        return Ok(ParsedSchedule::At(ts_ms));
    }
    if let Some(inner) = trimmed
        .strip_prefix("rate(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let mut parts = inner.split_whitespace();
        let val: i64 = parts
            .next()
            .ok_or_else(|| format!("Missing rate value in '{expr}'"))?
            .parse()
            .map_err(|_| format!("Invalid rate value in '{expr}'"))?;
        if val <= 0 {
            return Err("Rate value must be positive".to_owned());
        }
        let unit = parts
            .next()
            .ok_or_else(|| format!("Missing rate unit in '{expr}'"))?;
        let mult_ms: i64 = match unit.to_ascii_lowercase().as_str() {
            "second" | "seconds" => 1_000,
            "minute" | "minutes" => 60_000,
            "hour" | "hours" => 3_600_000,
            "day" | "days" => 86_400_000,
            other => return Err(format!("Unsupported rate unit '{other}'")),
        };
        return Ok(ParsedSchedule::Rate(val.saturating_mul(mult_ms)));
    }
    if let Some(inner) = trimmed
        .strip_prefix("cron(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let fields: Vec<&str> = inner.split_whitespace().collect();
        if fields.len() != 6 {
            return Err(format!(
                "AWS cron expression must have 6 fields, got {}",
                fields.len()
            ));
        }
        let minute = CronField::parse(fields.first().copied().unwrap_or("*"), 59)?;
        let hour = CronField::parse(fields.get(1).copied().unwrap_or("*"), 23)?;
        return Ok(ParsedSchedule::Cron { minute, hour });
    }
    Err(format!(
        "Unsupported ScheduleExpression '{expr}': expected at(...), rate(...), or cron(...)"
    ))
}

fn compute_initial_fire_ms(parsed: ParsedSchedule, now_ms: i64) -> Option<i64> {
    match parsed {
        ParsedSchedule::At(ts_ms) => Some(ts_ms),
        ParsedSchedule::Rate(interval_ms) => Some(now_ms.saturating_add(interval_ms)),
        ParsedSchedule::Cron { minute, hour } => next_cron_match_ms(now_ms, minute, hour),
    }
}

fn next_cron_match_ms(after_ms: i64, minute: CronField, hour: CronField) -> Option<i64> {
    // Advance to the next whole minute and scan up to 48 hours (2880 minutes).
    let base_secs = (after_ms / 60_000).saturating_add(1).saturating_mul(60);
    for step in 0..2_880_i64 {
        let candidate_secs = base_secs.saturating_add(step.saturating_mul(60));
        let secs_in_day = candidate_secs.rem_euclid(86_400);
        let h = u32::try_from(secs_in_day / 3_600).ok()?;
        let m = u32::try_from((secs_in_day % 3_600) / 60).ok()?;
        if minute.matches(m) && hour.matches(h) {
            return Some(candidate_secs.saturating_mul(1_000));
        }
    }
    None
}

/// Parse an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[Z]`) into epoch milliseconds
/// without extra date-crate dependencies (Howard Hinnant's civil-to-days algorithm).
fn parse_iso8601_utc_ms(raw: &str) -> Result<i64, String> {
    let cleaned = raw.trim().trim_end_matches('Z');
    let (date_part, time_part) = cleaned
        .split_once('T')
        .ok_or_else(|| format!("Invalid at(...) timestamp '{raw}': missing 'T'"))?;
    let mut d = date_part.split('-');
    let year: i64 = d
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid year in '{raw}'"))?;
    let month: u32 = d
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid month in '{raw}'"))?;
    let day: u32 = d
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid day in '{raw}'"))?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!("Calendar date out of range in '{raw}'"));
    }

    let time_no_frac = time_part.split('.').next().unwrap_or(time_part);
    let mut t = time_no_frac.split(':');
    let hour: i64 = t
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid hour in '{raw}'"))?;
    let min: i64 = t
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid minute in '{raw}'"))?;
    let sec: i64 = t
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid second in '{raw}'"))?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=59).contains(&sec) {
        return Err(format!("Time of day out of range in '{raw}'"));
    }

    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;
    let total_secs = days_since_epoch
        .saturating_mul(86_400)
        .saturating_add(hour.saturating_mul(3_600))
        .saturating_add(min.saturating_mul(60))
        .saturating_add(sec);
    Ok(total_secs.saturating_mul(1_000))
}

fn parse_query_map(query: Option<&str>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(raw) = query else {
        return map;
    };
    for pair in raw.split('&').filter(|s| !s.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_owned(), v.to_owned());
        } else {
            map.insert(pair.to_owned(), String::new());
        }
    }
    map
}

fn err_json(status: StatusCode, message: &str) -> (StatusCode, Value) {
    (status, json!({ "Message": message }))
}

fn is_sigv4_s3(req: &http::Request<Incoming>) -> bool {
    req.headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|auth| auth.contains("/s3/aws4_request"))
}

/// Gateway router for Amazon `EventBridge` Scheduler (`scheduler`).
pub(crate) struct SchedulerServiceRouter {
    provider: Arc<RustackScheduler>,
}

impl SchedulerServiceRouter {
    pub(crate) fn new(provider: Arc<RustackScheduler>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for SchedulerServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::Scheduler
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        if is_sigv4_s3(req) {
            return false;
        }
        let path = req.uri().path();
        path == "/schedules"
            || path.starts_with("/schedules/")
            || path == "/schedule-groups"
            || path.starts_with("/schedule-groups/")
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let method = req.method().clone();
            let path = req.uri().path().to_owned();
            let query = parse_query_map(req.uri().query());
            let body_bytes = match Limited::new(req.into_body(), MAX_SCHEDULER_BODY_BYTES)
                .collect()
                .await
            {
                Ok(collected) => collected.to_bytes(),
                Err(err) => {
                    return Ok(build_json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "Message": err.to_string() }),
                    ));
                }
            };
            let body_json: Value = if body_bytes.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(err) => {
                        return Ok(build_json_response(
                            StatusCode::BAD_REQUEST,
                            &json!({ "Message": format!("Invalid JSON body: {err}") }),
                        ));
                    }
                }
            };
            let (status, payload) = provider.handle_request(&method, &path, &query, &body_json);
            Ok(build_json_response(status, &payload))
        })
    }
}

fn build_json_response(status: StatusCode, payload: &Value) -> http::Response<GatewayBody> {
    http::Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(gateway_body_from_string(payload.to_string()))
        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")))
}
