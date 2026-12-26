//! Validated domain value types shared across all Rustack services.
//!
//! Boundary validation runs once in constructors / [`FromStr`] / [`TryFrom`]
//! so downstream service logic operates on provably valid values without
//! repeating ad-hoc string checks.

use std::{borrow::Cow, fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{RustackError, tenant::DEFAULT_NAMESPACE};

/// AWS Account ID (12-digit numeric string).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountId(String);

impl AccountId {
    /// Default account ID used by `LocalStack` and Rustack.
    pub const DEFAULT: &str = "000000000000";

    /// Create a new account ID from a string.
    ///
    /// # Errors
    /// Returns [`RustackError::InvalidAccountId`] if the input is not a 12-digit ASCII number.
    pub fn new(id: impl Into<String>) -> Result<Self, RustackError> {
        let id = id.into();
        if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(RustackError::InvalidAccountId(id));
        }
        Ok(Self(id))
    }

    /// Get the account ID as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for AccountId {
    fn default() -> Self {
        Self(Self::DEFAULT.to_owned())
    }
}

impl From<AccountId> for String {
    fn from(value: AccountId) -> Self {
        value.0
    }
}

impl TryFrom<String> for AccountId {
    type Error = RustackError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for AccountId {
    type Error = RustackError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl FromStr for AccountId {
    type Err = RustackError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// AWS Region identifier (e.g. `"us-east-1"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AwsRegion(String);

impl AwsRegion {
    /// Default region used by `LocalStack` and Rustack.
    pub const DEFAULT: &str = "us-east-1";

    /// Create a new region without strict charset validation (backwards-compatible).
    #[must_use]
    pub fn new(region: impl Into<String>) -> Self {
        Self(region.into())
    }

    /// Create a validated AWS region identifier (`1..=64` ASCII `[a-z0-9-]`).
    ///
    /// # Errors
    /// Returns [`RustackError::InvalidRegion`] if empty, oversized, or containing invalid
    /// characters.
    pub fn parse_validated(region: impl Into<String>) -> Result<Self, RustackError> {
        let region = region.into();
        if region.is_empty()
            || region.len() > 64
            || !region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || region.starts_with('-')
            || region.ends_with('-')
        {
            return Err(RustackError::InvalidRegion(region));
        }
        Ok(Self(region))
    }

    /// Get the region as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for AwsRegion {
    fn default() -> Self {
        Self(Self::DEFAULT.to_owned())
    }
}

impl FromStr for AwsRegion {
    type Err = RustackError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_validated(s)
    }
}

impl fmt::Display for AwsRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated Amazon Resource Name (`arn:{partition}:{service}:{region}:{account}:{resource}`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Arn {
    raw: String,
    partition_end: usize,
    service_end: usize,
    region_end: usize,
    account_end: usize,
}

impl Arn {
    /// Maximum byte length permitted for an ARN at trust boundaries.
    pub const MAX_LEN: usize = 2048;

    /// Parse and validate an AWS ARN string.
    ///
    /// # Errors
    /// Returns [`RustackError::InvalidArn`] if the input does not match the 6-part
    /// `arn:partition:service:region:account:resource` grammar or exceeds [`Self::MAX_LEN`].
    pub fn parse(raw: impl Into<String>) -> Result<Self, RustackError> {
        let raw = raw.into();
        if raw.len() > Self::MAX_LEN || !raw.starts_with("arn:") {
            return Err(RustackError::InvalidArn(raw));
        }
        let mut colons = raw.match_indices(':').map(|(i, _)| i);
        let Some(c0) = colons.next() else {
            return Err(RustackError::InvalidArn(raw));
        };
        let Some(c1) = colons.next() else {
            return Err(RustackError::InvalidArn(raw));
        };
        let Some(c2) = colons.next() else {
            return Err(RustackError::InvalidArn(raw));
        };
        let Some(c3) = colons.next() else {
            return Err(RustackError::InvalidArn(raw));
        };
        let Some(c4) = colons.next() else {
            return Err(RustackError::InvalidArn(raw));
        };
        let partition = raw.get(c0 + 1..c1).unwrap_or("");
        let service = raw.get(c1 + 1..c2).unwrap_or("");
        let resource = raw.get(c4 + 1..).unwrap_or("");
        if partition.is_empty() || service.is_empty() || resource.is_empty() {
            return Err(RustackError::InvalidArn(raw));
        }
        Ok(Self {
            raw,
            partition_end: c1,
            service_end: c2,
            region_end: c3,
            account_end: c4,
        })
    }

    /// Full ARN string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Partition component (e.g. `"aws"`).
    #[must_use]
    pub fn partition(&self) -> &str {
        self.raw.get(4..self.partition_end).unwrap_or("")
    }

    /// Service component (e.g. `"dynamodb"`, `"s3"`, `"sqs"`).
    #[must_use]
    pub fn service(&self) -> &str {
        self.raw
            .get(self.partition_end + 1..self.service_end)
            .unwrap_or("")
    }

    /// Region component (may be empty for global services like S3/IAM).
    #[must_use]
    pub fn region(&self) -> &str {
        self.raw
            .get(self.service_end + 1..self.region_end)
            .unwrap_or("")
    }

    /// Account ID component (may be empty for S3 buckets).
    #[must_use]
    pub fn account_id(&self) -> &str {
        self.raw
            .get(self.region_end + 1..self.account_end)
            .unwrap_or("")
    }

    /// Resource component (everything after the 5th colon).
    #[must_use]
    pub fn resource(&self) -> &str {
        self.raw.get(self.account_end + 1..).unwrap_or("")
    }
}

impl From<Arn> for String {
    fn from(value: Arn) -> Self {
        value.raw
    }
}

impl TryFrom<String> for Arn {
    type Error = RustackError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<&str> for Arn {
    type Error = RustackError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl FromStr for Arn {
    type Err = RustackError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for Arn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// Validated isolated multi-tenant namespace (`X-Rustack-Namespace`).
///
/// Enforces non-empty, non-`"default"`, `<= 32` ASCII `[A-Za-z0-9_-]` bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NamespaceName(String);

impl NamespaceName {
    /// Maximum byte length for an isolated namespace name.
    pub const MAX_LEN: usize = 32;

    /// Parse and validate an isolated namespace name.
    ///
    /// # Errors
    /// Returns [`RustackError::InvalidNamespace`] if empty, `"default"`, oversized,
    /// or containing disallowed characters.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, RustackError> {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty()
            || trimmed == DEFAULT_NAMESPACE
            || trimmed.len() > Self::MAX_LEN
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(RustackError::InvalidNamespace(trimmed.to_owned()));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Borrow the validated namespace name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `DynamoDB` physical table prefix for this namespace (`__ns__{ns}__`).
    #[must_use]
    pub fn dynamodb_prefix(&self) -> String {
        crate::tenant::dynamodb_namespace_prefix(&self.0)
    }

    /// S3-valid physical bucket prefix for this namespace (`ns-{slug}-`).
    #[must_use]
    pub fn s3_prefix(&self) -> String {
        crate::tenant::s3_namespace_prefix(&self.0)
    }

    /// SSM parameter path prefix for this namespace (`/__ns__/{ns}`).
    #[must_use]
    pub fn ssm_prefix(&self) -> String {
        crate::tenant::ssm_namespace_prefix(&self.0)
    }

    /// Secrets Manager secret name prefix for this namespace (`__ns__{ns}__`).
    #[must_use]
    pub fn secret_prefix(&self) -> String {
        crate::tenant::secret_namespace_prefix(&self.0)
    }

    /// SQS queue name prefix for this namespace (`ns-{slug}-`).
    #[must_use]
    pub fn sqs_prefix(&self) -> String {
        crate::tenant::sqs_namespace_prefix(&self.0)
    }
}

impl From<NamespaceName> for String {
    fn from(value: NamespaceName) -> Self {
        value.0
    }
}

impl TryFrom<String> for NamespaceName {
    type Error = RustackError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<&str> for NamespaceName {
    type Error = RustackError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl FromStr for NamespaceName {
    type Err = RustackError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for NamespaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated hot/cold snapshot name (`1..=64` ASCII `[A-Za-z0-9._-]`, no path traversal).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SnapshotName(String);

impl SnapshotName {
    /// Maximum byte length for a snapshot name.
    pub const MAX_LEN: usize = 64;

    /// Parse and validate a snapshot name.
    ///
    /// # Errors
    /// Returns [`RustackError::InvalidSnapshotName`] if empty, oversized, containing
    /// path separators or `..`, or characters outside `[A-Za-z0-9._-]`.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, RustackError> {
        let s = raw.as_ref();
        if s.is_empty()
            || s.len() > Self::MAX_LEN
            || s.contains("..")
            || s.starts_with('.')
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        {
            return Err(RustackError::InvalidSnapshotName(s.to_owned()));
        }
        Ok(Self(s.to_owned()))
    }

    /// Borrow the validated snapshot name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<SnapshotName> for String {
    fn from(value: SnapshotName) -> Self {
        value.0
    }
}

impl TryFrom<String> for SnapshotName {
    type Error = RustackError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<&str> for SnapshotName {
    type Error = RustackError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl FromStr for SnapshotName {
    type Err = RustackError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for SnapshotName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Typed AWS operation name avoiding allocations for interned hot-path operations.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct OperationName(Cow<'static, str>);

impl OperationName {
    /// Construct from a static operation name without allocating.
    #[must_use]
    pub const fn borrowed(name: &'static str) -> Self {
        Self(Cow::Borrowed(name))
    }

    /// Construct from an owned string.
    #[must_use]
    pub fn owned(name: String) -> Self {
        Self(Cow::Owned(name))
    }

    /// Borrow the underlying operation name slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_ref()
    }
}

impl AsRef<str> for OperationName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for OperationName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_create_valid_account_id() {
        let id = AccountId::new("123456789012").unwrap();
        assert_eq!(id.as_str(), "123456789012");
        assert_eq!("123456789012".parse::<AccountId>().unwrap(), id);
    }

    #[test]
    fn test_should_reject_invalid_account_id() {
        assert!(AccountId::new("12345").is_err());
        assert!(AccountId::new("abcdefghijkl").is_err());
        assert!(AccountId::new("1234567890123").is_err());
    }

    #[test]
    fn test_should_use_default_account_id() {
        let id = AccountId::default();
        assert_eq!(id.as_str(), "000000000000");
    }

    #[test]
    fn test_should_create_and_validate_region() {
        let region = AwsRegion::new("eu-west-1");
        assert_eq!(region.as_str(), "eu-west-1");
        assert!("ap-southeast-1".parse::<AwsRegion>().is_ok());
        assert!("US_EAST_1".parse::<AwsRegion>().is_err());
        assert!("-bad".parse::<AwsRegion>().is_err());
    }

    #[test]
    fn test_should_parse_and_reject_arns() {
        let arn: Arn = "arn:aws:dynamodb:us-east-1:000000000000:table/orders"
            .parse()
            .unwrap();
        assert_eq!(arn.partition(), "aws");
        assert_eq!(arn.service(), "dynamodb");
        assert_eq!(arn.region(), "us-east-1");
        assert_eq!(arn.account_id(), "000000000000");
        assert_eq!(arn.resource(), "table/orders");

        let s3_arn: Arn = "arn:aws:s3:::my-bucket/path/file.txt".parse().unwrap();
        assert_eq!(s3_arn.service(), "s3");
        assert_eq!(s3_arn.region(), "");
        assert_eq!(s3_arn.account_id(), "");
        assert_eq!(s3_arn.resource(), "my-bucket/path/file.txt");

        assert!("not-an-arn".parse::<Arn>().is_err());
        assert!("arn:aws::us-east-1:000000000000:x".parse::<Arn>().is_err());
        assert!("arn:aws:s3:::".parse::<Arn>().is_err());
    }

    #[test]
    fn test_should_validate_namespace_and_snapshot_names() {
        let ns: NamespaceName = "ci-job_42".parse().unwrap();
        assert_eq!(ns.dynamodb_prefix(), "__ns__ci-job_42__");
        assert_eq!(ns.s3_prefix(), "ns-ci-job-42-");
        assert!("default".parse::<NamespaceName>().is_err());
        assert!("bad/slash".parse::<NamespaceName>().is_err());

        let snap: SnapshotName = "golden-v1.0_base".parse().unwrap();
        assert_eq!(snap.as_str(), "golden-v1.0_base");
        assert!("../escape".parse::<SnapshotName>().is_err());
        assert!(".hidden".parse::<SnapshotName>().is_err());
        assert!("".parse::<SnapshotName>().is_err());
    }
}
