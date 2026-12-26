//! Pure-Rust Amazon Route 53 (`route53`) REST-XML implementation coupled with
//! [`FaultRegistry::is_region_blackout`] for live multi-region failover simulation.
//!
//! Supported endpoints (`/2013-04-01/...`):
//! - `POST /2013-04-01/hostedzone` (`CreateHostedZone`)
//! - `GET /2013-04-01/hostedzone` (`ListHostedZones`)
//! - `GET /2013-04-01/hostedzone/{id}` (`GetHostedZone`)
//! - `DELETE /2013-04-01/hostedzone/{id}` (`DeleteHostedZone`)
//! - `POST /2013-04-01/hostedzone/{id}/rrset` (`ChangeResourceRecordSets`)
//! - `GET /2013-04-01/hostedzone/{id}/rrset` (`ListResourceRecordSets`)
//! - `POST /2013-04-01/healthcheck` (`CreateHealthCheck`)
//! - `GET /2013-04-01/healthcheck` (`ListHealthChecks`)
//! - `GET /2013-04-01/healthcheck/{id}` (`GetHealthCheck`)
//! - `GET /2013-04-01/healthcheck/{id}/status` (`GetHealthCheckStatus`)
//! - `POST /2013-04-01/healthcheck/{id}` (`UpdateHealthCheck`)
//! - `DELETE /2013-04-01/healthcheck/{id}` (`DeleteHealthCheck`)
//! - `GET /2013-04-01/testdnsanswer` (`TestDNSAnswer`)

use std::{
    collections::BTreeMap, convert::Infallible, fmt::Write as _, future::Future, pin::Pin,
    sync::Arc,
};

use dashmap::DashMap;
use http::{Method, StatusCode, header::AUTHORIZATION};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{ServiceId, clock::global as sim_clock, faults::FaultRegistry};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

const ROUTE53_XMLNS: &str = "https://route53.amazonaws.com/doc/2013-04-01/";
const MAX_ROUTE53_BODY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
struct ResourceRecordSet {
    name: String,
    record_type: String,
    ttl: u64,
    set_identifier: Option<String>,
    weight: Option<u64>,
    region: Option<String>,
    failover: Option<String>,
    health_check_id: Option<String>,
    values: Vec<String>,
}

#[derive(Debug, Clone)]
struct HostedZoneRecord {
    id: String,
    name: String,
    caller_reference: String,
    comment: String,
    records: Vec<ResourceRecordSet>,
}

#[derive(Debug, Clone)]
struct HealthCheckRecord {
    id: String,
    caller_reference: String,
    check_type: String,
    target: String,
    port: u16,
    resource_path: Option<String>,
    region: Option<String>,
    inverted: bool,
    disabled: bool,
    manual_unhealthy: bool,
}

/// In-memory hot snapshot of Route 53 hosted zones and health checks.
#[derive(Debug, Clone)]
pub(crate) struct Route53Snapshot {
    zones: Vec<(String, HostedZoneRecord)>,
    health_checks: Vec<(String, HealthCheckRecord)>,
}

/// Pure-Rust Amazon Route 53 provider with live `RegionBlackout` failover coupling.
#[derive(Debug)]
pub(crate) struct RustackRoute53 {
    faults: Arc<FaultRegistry>,
    zones: DashMap<String, HostedZoneRecord>,
    health_checks: DashMap<String, HealthCheckRecord>,
}

impl RustackRoute53 {
    pub(crate) fn new(faults: Arc<FaultRegistry>) -> Self {
        Self {
            faults,
            zones: DashMap::new(),
            health_checks: DashMap::new(),
        }
    }

    /// Clear all hosted zones, record sets, and health checks.
    pub(crate) fn reset(&self) {
        self.zones.clear();
        self.health_checks.clear();
    }

    /// Export an in-memory hot snapshot of all hosted zones and health checks.
    #[must_use]
    pub(crate) fn export_snapshot(&self) -> Route53Snapshot {
        Route53Snapshot {
            zones: self
                .zones
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            health_checks: self
                .health_checks
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
        }
    }

    /// Restore all hosted zones and health checks from a hot snapshot.
    pub(crate) fn import_snapshot(&self, snapshot: Route53Snapshot) {
        self.zones.clear();
        self.health_checks.clear();
        for (k, v) in snapshot.zones {
            self.zones.insert(k, v);
        }
        for (k, v) in snapshot.health_checks {
            self.health_checks.insert(k, v);
        }
    }

    /// Override a health check's live health state (used by Chaos Studio & admin drills).
    pub(crate) fn set_health_check_status(&self, id: &str, healthy: bool) -> Result<Value, String> {
        let mut hc = self
            .health_checks
            .get_mut(id)
            .ok_or_else(|| format!("HealthCheck '{id}' does not exist"))?;
        hc.manual_unhealthy = !healthy;
        let effective = self.evaluate_health_check(&hc);
        Ok(json!({
            "healthCheckId": id,
            "manualUnhealthy": hc.manual_unhealthy,
            "effectiveHealthy": effective,
            "region": hc.region,
        }))
    }

    /// Telemetry snapshot for `/_rustack/admin/stats` and Chaos Studio 5.0.
    #[must_use]
    pub(crate) fn stats_summary(&self) -> Value {
        let records_total: usize = self.zones.iter().map(|z| z.records.len()).sum();
        let checks: Vec<Value> = self
            .health_checks
            .iter()
            .map(|e| {
                let hc = e.value();
                let healthy = self.evaluate_health_check(hc);
                json!({
                    "id": hc.id,
                    "target": hc.target,
                    "region": hc.region,
                    "disabled": hc.disabled,
                    "healthy": healthy,
                })
            })
            .collect();
        json!({
            "hostedZones": self.zones.len(),
            "recordSets": records_total,
            "healthChecks": checks,
        })
    }

    fn evaluate_health_check(&self, hc: &HealthCheckRecord) -> bool {
        if hc.disabled {
            return false;
        }
        let region_down = hc
            .region
            .as_deref()
            .is_some_and(|r| self.faults.is_region_blackout(r));
        let base_healthy = !hc.manual_unhealthy && !region_down;
        if hc.inverted {
            !base_healthy
        } else {
            base_healthy
        }
    }

    fn is_record_healthy(&self, rec: &ResourceRecordSet) -> bool {
        if let Some(ref hc_id) = rec.health_check_id {
            if let Some(hc) = self.health_checks.get(hc_id) {
                if !self.evaluate_health_check(&hc) {
                    return false;
                }
            }
        }
        if let Some(ref region) = rec.region
            && self.faults.is_region_blackout(region)
        {
            return false;
        }
        true
    }

    fn create_hosted_zone(&self, xml: &str) -> (StatusCode, String) {
        let raw_name = extract_xml_tag(xml, "Name").unwrap_or_default();
        if raw_name.trim().is_empty() {
            return xml_error(
                StatusCode::BAD_REQUEST,
                "InvalidInput",
                "Hosted zone Name is required",
            );
        }
        let fqdn = normalize_fqdn(&raw_name);
        let caller_ref = extract_xml_tag(xml, "CallerReference")
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
        let comment = extract_xml_tag(xml, "Comment").unwrap_or_default();
        let zone_id = format!(
            "Z{}",
            Uuid::new_v4().simple().to_string()[..12].to_uppercase()
        );
        let record = HostedZoneRecord {
            id: zone_id.clone(),
            name: fqdn.clone(),
            caller_reference: caller_ref.clone(),
            comment: comment.clone(),
            records: Vec::new(),
        };
        self.zones.insert(zone_id.clone(), record);
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CreateHostedZoneResponse \
             xmlns=\"{ROUTE53_XMLNS}\"><HostedZone><Id>/hostedzone/{zone_id}</Id><Name>{}</\
             Name><CallerReference>{}</CallerReference><Config><Comment>{}</\
             Comment><PrivateZone>false</PrivateZone></Config><ResourceRecordSetCount>0</\
             ResourceRecordSetCount></HostedZone><ChangeInfo><Id>/change/C{zone_id}</\
             Id><Status>INSYNC</Status><SubmittedAt>{}</SubmittedAt></\
             ChangeInfo><DelegationSet><NameServers><NameServer>ns-1.rustack.local</NameServer></\
             NameServers></DelegationSet></CreateHostedZoneResponse>",
            xml_escape(&fqdn),
            xml_escape(&caller_ref),
            xml_escape(&comment),
            sim_clock().now_utc().to_rfc3339(),
        );
        (StatusCode::CREATED, body)
    }

    fn list_hosted_zones(&self) -> (StatusCode, String) {
        let mut items = String::new();
        for z in &self.zones {
            let _ = write!(
                items,
                "<HostedZone><Id>/hostedzone/{}</Id><Name>{}</Name><CallerReference>{}</\
                 CallerReference><Config><Comment>{}</Comment><PrivateZone>false</PrivateZone></\
                 Config><ResourceRecordSetCount>{}</ResourceRecordSetCount></HostedZone>",
                z.id,
                xml_escape(&z.name),
                xml_escape(&z.caller_reference),
                xml_escape(&z.comment),
                z.records.len(),
            );
        }
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListHostedZonesResponse \
             xmlns=\"{ROUTE53_XMLNS}\"><HostedZones>{items}</HostedZones><IsTruncated>false</\
             IsTruncated><MaxItems>100</MaxItems></ListHostedZonesResponse>"
        );
        (StatusCode::OK, body)
    }

    fn get_hosted_zone(&self, zone_id: &str) -> (StatusCode, String) {
        let Some(z) = self.zones.get(zone_id) else {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHostedZone",
                &format!("No hosted zone found with ID: {zone_id}"),
            );
        };
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><GetHostedZoneResponse \
             xmlns=\"{ROUTE53_XMLNS}\"><HostedZone><Id>/hostedzone/{}</Id><Name>{}</\
             Name><CallerReference>{}</CallerReference><Config><Comment>{}</\
             Comment><PrivateZone>false</PrivateZone></Config><ResourceRecordSetCount>{}</\
             ResourceRecordSetCount></HostedZone><DelegationSet><NameServers><NameServer>ns-1.\
             rustack.local</NameServer></NameServers></DelegationSet></GetHostedZoneResponse>",
            z.id,
            xml_escape(&z.name),
            xml_escape(&z.caller_reference),
            xml_escape(&z.comment),
            z.records.len(),
        );
        (StatusCode::OK, body)
    }

    fn delete_hosted_zone(&self, zone_id: &str) -> (StatusCode, String) {
        if self.zones.remove(zone_id).is_none() {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHostedZone",
                &format!("No hosted zone found with ID: {zone_id}"),
            );
        }
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteHostedZoneResponse \
             xmlns=\"{ROUTE53_XMLNS}\"><ChangeInfo><Id>/change/C{zone_id}</Id><Status>INSYNC</\
             Status><SubmittedAt>{}</SubmittedAt></ChangeInfo></DeleteHostedZoneResponse>",
            sim_clock().now_utc().to_rfc3339(),
        );
        (StatusCode::OK, body)
    }

    fn change_resource_record_sets(&self, zone_id: &str, xml: &str) -> (StatusCode, String) {
        let Some(mut zone) = self.zones.get_mut(zone_id) else {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHostedZone",
                &format!("No hosted zone found with ID: {zone_id}"),
            );
        };
        let changes = extract_all_xml_blocks(xml, "Change");
        if changes.is_empty() {
            return xml_error(
                StatusCode::BAD_REQUEST,
                "InvalidInput",
                "At least one <Change> block is required",
            );
        }
        for block in changes {
            let action = extract_xml_tag(block, "Action")
                .unwrap_or_default()
                .to_ascii_uppercase();
            let Some(rrs_block) = extract_xml_block(block, "ResourceRecordSet") else {
                continue;
            };
            let name = normalize_fqdn(&extract_xml_tag(rrs_block, "Name").unwrap_or_default());
            let record_type = extract_xml_tag(rrs_block, "Type")
                .unwrap_or_else(|| "A".to_owned())
                .to_ascii_uppercase();
            let ttl = extract_xml_tag(rrs_block, "TTL")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(60);
            let set_identifier = extract_xml_tag(rrs_block, "SetIdentifier");
            let weight = extract_xml_tag(rrs_block, "Weight").and_then(|v| v.parse::<u64>().ok());
            let region = extract_xml_tag(rrs_block, "Region");
            let failover = extract_xml_tag(rrs_block, "Failover").map(|s| s.to_ascii_uppercase());
            let health_check_id = extract_xml_tag(rrs_block, "HealthCheckId");
            let mut values = extract_all_xml_tags(rrs_block, "Value");
            if values.is_empty()
                && let Some(alias_dns) = extract_xml_tag(rrs_block, "DNSName")
            {
                values.push(alias_dns);
            }
            let rrs = ResourceRecordSet {
                name: name.clone(),
                record_type: record_type.clone(),
                ttl,
                set_identifier: set_identifier.clone(),
                weight,
                region,
                failover,
                health_check_id,
                values,
            };

            let matches_key = |r: &ResourceRecordSet| {
                r.name.eq_ignore_ascii_case(&name)
                    && r.record_type.eq_ignore_ascii_case(&record_type)
                    && r.set_identifier == set_identifier
            };
            match action.as_str() {
                "CREATE" => {
                    if zone.records.iter().any(matches_key) {
                        return xml_error(
                            StatusCode::BAD_REQUEST,
                            "InvalidChangeBatch",
                            &format!("RRSet {name} ({record_type}) already exists"),
                        );
                    }
                    zone.records.push(rrs);
                }
                "UPSERT" => {
                    zone.records.retain(|r| !matches_key(r));
                    zone.records.push(rrs);
                }
                "DELETE" => {
                    zone.records.retain(|r| !matches_key(r));
                }
                _ => {
                    return xml_error(
                        StatusCode::BAD_REQUEST,
                        "InvalidChangeBatch",
                        &format!("Unsupported change action '{action}'"),
                    );
                }
            }
        }
        let change_id = format!(
            "C{}",
            Uuid::new_v4().simple().to_string()[..12].to_uppercase()
        );
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ChangeResourceRecordSetsResponse \
             xmlns=\"{ROUTE53_XMLNS}\"><ChangeInfo><Id>/change/{change_id}</Id><Status>INSYNC</\
             Status><SubmittedAt>{}</SubmittedAt></ChangeInfo></ChangeResourceRecordSetsResponse>",
            sim_clock().now_utc().to_rfc3339(),
        );
        (StatusCode::OK, body)
    }

    fn list_resource_record_sets(&self, zone_id: &str) -> (StatusCode, String) {
        let Some(zone) = self.zones.get(zone_id) else {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHostedZone",
                &format!("No hosted zone found with ID: {zone_id}"),
            );
        };
        let mut items = String::new();
        for r in &zone.records {
            let _ = write!(
                items,
                "<ResourceRecordSet><Name>{}</Name><Type>{}</Type><TTL>{}</TTL>",
                xml_escape(&r.name),
                xml_escape(&r.record_type),
                r.ttl,
            );
            if let Some(ref sid) = r.set_identifier {
                let _ = write!(items, "<SetIdentifier>{}</SetIdentifier>", xml_escape(sid));
            }
            if let Some(w) = r.weight {
                let _ = write!(items, "<Weight>{w}</Weight>");
            }
            if let Some(ref reg) = r.region {
                let _ = write!(items, "<Region>{}</Region>", xml_escape(reg));
            }
            if let Some(ref fo) = r.failover {
                let _ = write!(items, "<Failover>{}</Failover>", xml_escape(fo));
            }
            if let Some(ref hcid) = r.health_check_id {
                let _ = write!(items, "<HealthCheckId>{}</HealthCheckId>", xml_escape(hcid));
            }
            items.push_str("<ResourceRecords>");
            for val in &r.values {
                let _ = write!(
                    items,
                    "<ResourceRecord><Value>{}</Value></ResourceRecord>",
                    xml_escape(val)
                );
            }
            items.push_str("</ResourceRecords></ResourceRecordSet>");
        }
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListResourceRecordSetsResponse \
             xmlns=\"{ROUTE53_XMLNS}\"><ResourceRecordSets>{items}</\
             ResourceRecordSets><IsTruncated>false</IsTruncated><MaxItems>100</MaxItems></\
             ListResourceRecordSetsResponse>"
        );
        (StatusCode::OK, body)
    }

    fn create_health_check(&self, xml: &str) -> (StatusCode, String) {
        let id = Uuid::new_v4().to_string();
        let caller_ref = extract_xml_tag(xml, "CallerReference")
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
        let check_type = extract_xml_tag(xml, "Type").unwrap_or_else(|| "HTTPS".to_owned());
        let target = extract_xml_tag(xml, "FullyQualifiedDomainName")
            .or_else(|| extract_xml_tag(xml, "IPAddress"))
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let port = extract_xml_tag(xml, "Port")
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(443);
        let resource_path = extract_xml_tag(xml, "ResourcePath");
        let region = extract_xml_tag(xml, "Region");
        let inverted =
            extract_xml_tag(xml, "Inverted").is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let disabled =
            extract_xml_tag(xml, "Disabled").is_some_and(|v| v.eq_ignore_ascii_case("true"));

        let hc = HealthCheckRecord {
            id: id.clone(),
            caller_reference: caller_ref,
            check_type,
            target,
            port,
            resource_path,
            region,
            inverted,
            disabled,
            manual_unhealthy: false,
        };
        let hc_xml = render_health_check_xml(&hc);
        self.health_checks.insert(id, hc);
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CreateHealthCheckResponse \
             xmlns=\"{ROUTE53_XMLNS}\">{hc_xml}</CreateHealthCheckResponse>"
        );
        (StatusCode::CREATED, body)
    }

    fn list_health_checks(&self) -> (StatusCode, String) {
        let mut items = String::new();
        for hc in &self.health_checks {
            items.push_str(&render_health_check_xml(hc.value()));
        }
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListHealthChecksResponse \
             xmlns=\"{ROUTE53_XMLNS}\"><HealthChecks>{items}</HealthChecks><IsTruncated>false</\
             IsTruncated><MaxItems>100</MaxItems></ListHealthChecksResponse>"
        );
        (StatusCode::OK, body)
    }

    fn get_health_check(&self, id: &str) -> (StatusCode, String) {
        let Some(hc) = self.health_checks.get(id) else {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHealthCheck",
                &format!("No health check found with ID: {id}"),
            );
        };
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><GetHealthCheckResponse \
             xmlns=\"{ROUTE53_XMLNS}\">{}</GetHealthCheckResponse>",
            render_health_check_xml(hc.value()),
        );
        (StatusCode::OK, body)
    }

    fn get_health_check_status(&self, id: &str) -> (StatusCode, String) {
        let Some(hc) = self.health_checks.get(id) else {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHealthCheck",
                &format!("No health check found with ID: {id}"),
            );
        };
        let healthy = self.evaluate_health_check(hc.value());
        let status_msg = if healthy {
            "Success: HTTP Status Code 200, OK"
        } else if hc
            .region
            .as_deref()
            .is_some_and(|r| self.faults.is_region_blackout(r))
        {
            "Failure: RegionBlackout fault active in target region"
        } else {
            "Failure: Health check marked unhealthy"
        };
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><GetHealthCheckStatusResponse \
             xmlns=\"{ROUTE53_XMLNS}\"\
             ><HealthCheckObservations><HealthCheckObservation><Region>{}</Region><IPAddress>127.\
             0.0.1</IPAddress><StatusReport><Status>{}</Status><CheckedTime>{}</CheckedTime></\
             StatusReport></HealthCheckObservation></HealthCheckObservations></\
             GetHealthCheckStatusResponse>",
            xml_escape(hc.region.as_deref().unwrap_or("us-east-1")),
            xml_escape(status_msg),
            sim_clock().now_utc().to_rfc3339(),
        );
        (StatusCode::OK, body)
    }

    fn update_health_check(&self, id: &str, xml: &str) -> (StatusCode, String) {
        let Some(mut hc) = self.health_checks.get_mut(id) else {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHealthCheck",
                &format!("No health check found with ID: {id}"),
            );
        };
        if let Some(inv) = extract_xml_tag(xml, "Inverted") {
            hc.inverted = inv.eq_ignore_ascii_case("true");
        }
        if let Some(dis) = extract_xml_tag(xml, "Disabled") {
            hc.disabled = dis.eq_ignore_ascii_case("true");
        }
        if let Some(reg) = extract_xml_tag(xml, "Region") {
            hc.region = Some(reg);
        }
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><UpdateHealthCheckResponse \
             xmlns=\"{ROUTE53_XMLNS}\">{}</UpdateHealthCheckResponse>",
            render_health_check_xml(&hc),
        );
        (StatusCode::OK, body)
    }

    fn delete_health_check(&self, id: &str) -> (StatusCode, String) {
        if self.health_checks.remove(id).is_none() {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHealthCheck",
                &format!("No health check found with ID: {id}"),
            );
        }
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteHealthCheckResponse \
             xmlns=\"{ROUTE53_XMLNS}\"/>"
        );
        (StatusCode::OK, body)
    }

    fn test_dns_answer(&self, query: &str) -> (StatusCode, String) {
        let params = parse_query(query);
        let raw_zone_id = params.get("hostedzoneid").cloned().unwrap_or_default();
        let zone_id = raw_zone_id
            .trim_start_matches("/hostedzone/")
            .trim_start_matches('/');
        let record_name = normalize_fqdn(params.get("recordname").map_or("", String::as_str));
        let record_type = params
            .get("recordtype")
            .map_or("A", String::as_str)
            .to_ascii_uppercase();

        let Some(zone) = self.zones.get(zone_id) else {
            return xml_error(
                StatusCode::NOT_FOUND,
                "NoSuchHostedZone",
                &format!("No hosted zone found with ID: {zone_id}"),
            );
        };

        let matching: Vec<&ResourceRecordSet> = zone
            .records
            .iter()
            .filter(|r| {
                r.name.eq_ignore_ascii_case(&record_name)
                    && r.record_type.eq_ignore_ascii_case(&record_type)
            })
            .collect();

        if matching.is_empty() {
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><TestDNSAnswerResponse \
                 xmlns=\"{ROUTE53_XMLNS}\"><Nameserver>ns-1.rustack.local</\
                 Nameserver><RecordName>{}</RecordName><RecordType>{}</RecordType><RecordData/\
                 ><ResponseCode>NXDOMAIN</ResponseCode><Protocol>UDP</Protocol></\
                 TestDNSAnswerResponse>",
                xml_escape(&record_name),
                xml_escape(&record_type),
            );
            return (StatusCode::OK, body);
        }

        // Select winning record honoring Failover, Weighted, Region, and live RegionBlackout.
        let selected = self.select_routing_winner(&matching);
        let mut entries = String::new();
        if let Some(winner) = selected {
            for v in &winner.values {
                let _ = write!(
                    entries,
                    "<RecordDataEntry>{}</RecordDataEntry>",
                    xml_escape(v)
                );
            }
        }
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><TestDNSAnswerResponse \
             xmlns=\"{ROUTE53_XMLNS}\"><Nameserver>ns-1.rustack.local</Nameserver><RecordName>{}</\
             RecordName><RecordType>{}</RecordType><RecordData>{entries}</\
             RecordData><ResponseCode>NOERROR</ResponseCode><Protocol>UDP</Protocol></\
             TestDNSAnswerResponse>",
            xml_escape(&record_name),
            xml_escape(&record_type),
        );
        (StatusCode::OK, body)
    }

    fn select_routing_winner<'a>(
        &self,
        matching: &[&'a ResourceRecordSet],
    ) -> Option<&'a ResourceRecordSet> {
        // 1. Failover policy: prefer healthy PRIMARY, fail over to healthy SECONDARY.
        if matching.iter().any(|r| r.failover.is_some()) {
            if let Some(primary) = matching
                .iter()
                .find(|r| r.failover.as_deref() == Some("PRIMARY") && self.is_record_healthy(r))
            {
                return Some(*primary);
            }
            if let Some(secondary) = matching
                .iter()
                .find(|r| r.failover.as_deref() == Some("SECONDARY") && self.is_record_healthy(r))
            {
                return Some(*secondary);
            }
            return matching.first().copied();
        }

        // 2. Weighted policy: prefer healthy record with highest positive weight.
        if matching.iter().any(|r| r.weight.is_some()) {
            let mut healthy_weighted: Vec<&ResourceRecordSet> = matching
                .iter()
                .copied()
                .filter(|r| r.weight.unwrap_or(0) > 0 && self.is_record_healthy(r))
                .collect();
            healthy_weighted.sort_by_key(|a| std::cmp::Reverse(a.weight));
            if let Some(best) = healthy_weighted.first() {
                return Some(*best);
            }
        }

        // 3. Latency / Region / Simple: prefer first healthy record, falling back to first.
        matching
            .iter()
            .copied()
            .find(|r| self.is_record_healthy(r))
            .or_else(|| matching.first().copied())
    }

    fn dispatch(
        &self,
        method: &Method,
        path: &str,
        query: &str,
        body: &str,
    ) -> (StatusCode, String) {
        let trimmed = path.trim_start_matches("/2013-04-01").trim_end_matches('/');
        if trimmed == "/testdnsanswer" && *method == Method::GET {
            return self.test_dns_answer(query);
        }
        if trimmed == "/hostedzone" {
            return match *method {
                Method::POST => self.create_hosted_zone(body),
                Method::GET => self.list_hosted_zones(),
                _ => xml_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "InvalidAction",
                    "Method not allowed",
                ),
            };
        }
        if let Some(rest) = trimmed.strip_prefix("/hostedzone/") {
            if let Some(zone_id) = rest.strip_suffix("/rrset") {
                return match *method {
                    Method::POST => self.change_resource_record_sets(zone_id, body),
                    Method::GET => self.list_resource_record_sets(zone_id),
                    _ => xml_error(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "InvalidAction",
                        "Method not allowed",
                    ),
                };
            }
            return match *method {
                Method::GET => self.get_hosted_zone(rest),
                Method::DELETE => self.delete_hosted_zone(rest),
                _ => xml_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "InvalidAction",
                    "Method not allowed",
                ),
            };
        }
        if trimmed == "/healthcheck" {
            return match *method {
                Method::POST => self.create_health_check(body),
                Method::GET => self.list_health_checks(),
                _ => xml_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "InvalidAction",
                    "Method not allowed",
                ),
            };
        }
        if let Some(rest) = trimmed.strip_prefix("/healthcheck/") {
            if let Some(hc_id) = rest.strip_suffix("/status") {
                return self.get_health_check_status(hc_id);
            }
            return match *method {
                Method::GET => self.get_health_check(rest),
                Method::POST => self.update_health_check(rest, body),
                Method::DELETE => self.delete_health_check(rest),
                _ => xml_error(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "InvalidAction",
                    "Method not allowed",
                ),
            };
        }
        xml_error(
            StatusCode::BAD_REQUEST,
            "InvalidAction",
            &format!("Unsupported Route 53 endpoint: {method} {path}"),
        )
    }
}

fn render_health_check_xml(hc: &HealthCheckRecord) -> String {
    let mut out = format!(
        "<HealthCheck><Id>{}</Id><CallerReference>{}</\
         CallerReference><HealthCheckConfig><FullyQualifiedDomainName>{}</\
         FullyQualifiedDomainName><Port>{}</Port><Type>{}</Type><Inverted>{}</\
         Inverted><Disabled>{}</Disabled>",
        xml_escape(&hc.id),
        xml_escape(&hc.caller_reference),
        xml_escape(&hc.target),
        hc.port,
        xml_escape(&hc.check_type),
        hc.inverted,
        hc.disabled,
    );
    if let Some(ref p) = hc.resource_path {
        let _ = write!(out, "<ResourcePath>{}</ResourcePath>", xml_escape(p));
    }
    if let Some(ref r) = hc.region {
        let _ = write!(out, "<Region>{}</Region>", xml_escape(r));
    }
    out.push_str("</HealthCheckConfig><HealthCheckVersion>1</HealthCheckVersion></HealthCheck>");
    out
}

fn normalize_fqdn(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.ends_with('.') || trimmed.is_empty() {
        trimmed.to_owned()
    } else {
        format!("{trimmed}.")
    }
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn xml_error(status: StatusCode, code: &str, message: &str) -> (StatusCode, String) {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ErrorResponse \
         xmlns=\"{ROUTE53_XMLNS}\"><Error><Type>Sender</Type><Code>{}</Code><Message>{}</\
         Message></Error></ErrorResponse>",
        xml_escape(code),
        xml_escape(message),
    );
    (status, body)
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rest = xml.get(start..)?;
    let end = rest.find(&close)?;
    Some(rest[..end].trim().to_owned())
}

fn extract_xml_block<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rest = xml.get(start..)?;
    let end = rest.find(&close)?;
    Some(&rest[..end])
}

fn extract_all_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut cursor = xml;
    while let Some(pos) = cursor.find(&open) {
        let after_open = &cursor[pos + open.len()..];
        let Some(end) = after_open.find(&close) else {
            break;
        };
        out.push(&after_open[..end]);
        cursor = &after_open[end + close.len()..];
    }
    out
}

fn extract_all_xml_tags(xml: &str, tag: &str) -> Vec<String> {
    extract_all_xml_blocks(xml, tag)
        .into_iter()
        .map(|s| s.trim().to_owned())
        .collect()
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(k.to_ascii_lowercase(), url_decode(v));
    }
    out
}

fn url_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(char::from(val));
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(' ');
        } else {
            out.push(char::from(bytes[i]));
        }
        i += 1;
    }
    out
}

fn xml_http_response(status: StatusCode, body: String) -> http::Response<GatewayBody> {
    let mut resp = http::Response::new(gateway_body_from_string(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/xml"),
    );
    resp
}

/// Gateway [`ServiceRouter`] adapter for Amazon Route 53.
pub(crate) struct Route53ServiceRouter {
    provider: Arc<RustackRoute53>,
}

impl Route53ServiceRouter {
    pub(crate) fn new(provider: Arc<RustackRoute53>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for Route53ServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::Route53
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        if req.uri().path().starts_with("/2013-04-01/") {
            return true;
        }
        req.headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|auth| auth.contains("/route53/aws4_request"))
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let method = req.method().clone();
            let path = req.uri().path().to_owned();
            let query = req.uri().query().unwrap_or("").to_owned();
            let body_bytes = if let Ok(c) = Limited::new(req.into_body(), MAX_ROUTE53_BODY_BYTES)
                .collect()
                .await
            {
                c.to_bytes()
            } else {
                let (st, xml) = xml_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "InvalidInput",
                    "Route 53 request body exceeds limit",
                );
                return Ok(xml_http_response(st, xml));
            };
            let body_str = String::from_utf8_lossy(&body_bytes);
            let (status, xml) = provider.dispatch(&method, &path, &query, &body_str);
            Ok(xml_http_response(status, xml))
        })
    }
}
