//! DynamoDB operation enum.

use std::fmt;

/// All supported DynamoDB operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DynamoDBOperation {
    // Table management
    /// Create a new table.
    CreateTable,
    /// Delete a table.
    DeleteTable,
    /// Update a table's settings.
    UpdateTable,
    /// Describe a table.
    DescribeTable,
    /// Describe continuous backup settings.
    DescribeContinuousBackups,
    /// Update continuous backup settings.
    UpdateContinuousBackups,
    /// Create an on-demand table backup.
    CreateBackup,
    /// Describe an existing backup.
    DescribeBackup,
    /// List table backups.
    ListBackups,
    /// Delete an existing backup.
    DeleteBackup,
    /// Restore a new table from a backup.
    RestoreTableFromBackup,
    /// Restore a new table from point-in-time recovery.
    RestoreTableToPointInTime,
    /// List all tables.
    ListTables,

    // Item CRUD
    /// Put (insert or replace) an item.
    PutItem,
    /// Get an item by primary key.
    GetItem,
    /// Update an item.
    UpdateItem,
    /// Delete an item by primary key.
    DeleteItem,

    // Query & Scan
    /// Query items by key condition.
    Query,
    /// Scan all items in a table.
    Scan,

    // Batch operations
    /// Batch get items from multiple tables.
    BatchGetItem,
    /// Batch write (put/delete) items to multiple tables.
    BatchWriteItem,

    // Tagging
    /// Add tags to a resource.
    TagResource,
    /// Remove tags from a resource.
    UntagResource,
    /// List tags for a resource.
    ListTagsOfResource,

    // Time to Live
    /// Describe the TTL settings for a table.
    DescribeTimeToLive,
    /// Update the TTL settings for a table.
    UpdateTimeToLive,

    // Transactions
    /// Get items atomically across tables.
    TransactGetItems,
    /// Write items atomically across tables.
    TransactWriteItems,

    // PartiQL
    /// Execute a single PartiQL statement (`SELECT`, `INSERT`, `UPDATE`, `DELETE`).
    ExecuteStatement,
    /// Execute up to 25 PartiQL statements in a batch.
    BatchExecuteStatement,
    /// Execute up to 100 PartiQL statements atomically as a transaction.
    ExecuteTransaction,

    // S3 Export & Import
    /// Export a table snapshot to an S3 bucket in DynamoDB JSON format.
    ExportTableToPointInTime,
    /// Describe an existing table export task.
    DescribeExport,
    /// List table export tasks.
    ListExports,
    /// Import items from an S3 bucket into a newly created DynamoDB table.
    ImportTable,
    /// Describe an existing table import task.
    DescribeImport,

    // Describe
    /// Describe account limits for DynamoDB.
    DescribeLimits,
    /// Describe regional endpoints for DynamoDB.
    DescribeEndpoints,
}

impl DynamoDBOperation {
    /// Returns the AWS operation name string.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CreateTable => "CreateTable",
            Self::DeleteTable => "DeleteTable",
            Self::UpdateTable => "UpdateTable",
            Self::DescribeTable => "DescribeTable",
            Self::DescribeContinuousBackups => "DescribeContinuousBackups",
            Self::UpdateContinuousBackups => "UpdateContinuousBackups",
            Self::CreateBackup => "CreateBackup",
            Self::DescribeBackup => "DescribeBackup",
            Self::ListBackups => "ListBackups",
            Self::DeleteBackup => "DeleteBackup",
            Self::RestoreTableFromBackup => "RestoreTableFromBackup",
            Self::RestoreTableToPointInTime => "RestoreTableToPointInTime",
            Self::ListTables => "ListTables",
            Self::PutItem => "PutItem",
            Self::GetItem => "GetItem",
            Self::UpdateItem => "UpdateItem",
            Self::DeleteItem => "DeleteItem",
            Self::Query => "Query",
            Self::Scan => "Scan",
            Self::BatchGetItem => "BatchGetItem",
            Self::BatchWriteItem => "BatchWriteItem",
            Self::TagResource => "TagResource",
            Self::UntagResource => "UntagResource",
            Self::ListTagsOfResource => "ListTagsOfResource",
            Self::DescribeTimeToLive => "DescribeTimeToLive",
            Self::UpdateTimeToLive => "UpdateTimeToLive",
            Self::TransactGetItems => "TransactGetItems",
            Self::TransactWriteItems => "TransactWriteItems",
            Self::ExecuteStatement => "ExecuteStatement",
            Self::BatchExecuteStatement => "BatchExecuteStatement",
            Self::ExecuteTransaction => "ExecuteTransaction",
            Self::ExportTableToPointInTime => "ExportTableToPointInTime",
            Self::DescribeExport => "DescribeExport",
            Self::ListExports => "ListExports",
            Self::ImportTable => "ImportTable",
            Self::DescribeImport => "DescribeImport",
            Self::DescribeLimits => "DescribeLimits",
            Self::DescribeEndpoints => "DescribeEndpoints",
        }
    }

    /// Parse an operation name string into a `DynamoDBOperation`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "CreateTable" => Some(Self::CreateTable),
            "DeleteTable" => Some(Self::DeleteTable),
            "UpdateTable" => Some(Self::UpdateTable),
            "DescribeTable" => Some(Self::DescribeTable),
            "DescribeContinuousBackups" => Some(Self::DescribeContinuousBackups),
            "UpdateContinuousBackups" => Some(Self::UpdateContinuousBackups),
            "CreateBackup" => Some(Self::CreateBackup),
            "DescribeBackup" => Some(Self::DescribeBackup),
            "ListBackups" => Some(Self::ListBackups),
            "DeleteBackup" => Some(Self::DeleteBackup),
            "RestoreTableFromBackup" => Some(Self::RestoreTableFromBackup),
            "RestoreTableToPointInTime" => Some(Self::RestoreTableToPointInTime),
            "ListTables" => Some(Self::ListTables),
            "PutItem" => Some(Self::PutItem),
            "GetItem" => Some(Self::GetItem),
            "UpdateItem" => Some(Self::UpdateItem),
            "DeleteItem" => Some(Self::DeleteItem),
            "Query" => Some(Self::Query),
            "Scan" => Some(Self::Scan),
            "BatchGetItem" => Some(Self::BatchGetItem),
            "BatchWriteItem" => Some(Self::BatchWriteItem),
            "TagResource" => Some(Self::TagResource),
            "UntagResource" => Some(Self::UntagResource),
            "ListTagsOfResource" => Some(Self::ListTagsOfResource),
            "DescribeTimeToLive" => Some(Self::DescribeTimeToLive),
            "UpdateTimeToLive" => Some(Self::UpdateTimeToLive),
            "TransactGetItems" => Some(Self::TransactGetItems),
            "TransactWriteItems" => Some(Self::TransactWriteItems),
            "ExecuteStatement" => Some(Self::ExecuteStatement),
            "BatchExecuteStatement" => Some(Self::BatchExecuteStatement),
            "ExecuteTransaction" => Some(Self::ExecuteTransaction),
            "ExportTableToPointInTime" => Some(Self::ExportTableToPointInTime),
            "DescribeExport" => Some(Self::DescribeExport),
            "ListExports" => Some(Self::ListExports),
            "ImportTable" => Some(Self::ImportTable),
            "DescribeImport" => Some(Self::DescribeImport),
            "DescribeLimits" => Some(Self::DescribeLimits),
            "DescribeEndpoints" => Some(Self::DescribeEndpoints),
            _ => None,
        }
    }
}

impl fmt::Display for DynamoDBOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
