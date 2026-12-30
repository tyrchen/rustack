//! Pure-Rust DynamoDB PartiQL execution engine (`ExecuteStatement` & `BatchExecuteStatement`).
//!
//! Compiles and executes `SELECT`, `INSERT INTO ... VALUE {...}`, `UPDATE ... SET ... WHERE ...`,
//! and `DELETE FROM ... WHERE ...` directly against [`RustackDynamoDB`]'s core operations so
//! GSIs, LSIs, DynamoDB Streams, TTL, MVCC, and FinOps telemetry remain 100% consistent.

use std::collections::HashMap;

use rustack_dynamodb_model::{
    AttributeValue,
    error::DynamoDBError,
    input::{DeleteItemInput, GetItemInput, PutItemInput, ScanInput, UpdateItemInput},
    types::ReturnValue,
};
use serde::{Deserialize, Serialize};

use crate::{
    provider::{RustackDynamoDB, validate_number_string, validate_numbers_in_value},
    storage::compare_number_strings,
};

/// Wire input for `DynamoDB_20120810.ExecuteStatement`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExecuteStatementInput {
    /// PartiQL statement string.
    pub statement: String,
    /// Optional positional `?` parameters in DynamoDB AttributeValue JSON wire format.
    #[serde(default)]
    pub parameters: Vec<AttributeValue>,
    /// Optional strong consistency flag for `SELECT`.
    #[serde(default)]
    pub consistent_read: Option<bool>,
    /// Optional max items limit.
    #[serde(default)]
    pub limit: Option<i32>,
    /// Optional pagination token.
    #[serde(default)]
    pub next_token: Option<String>,
}

/// Wire output for `DynamoDB_20120810.ExecuteStatement`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExecuteStatementOutput {
    /// Returned items.
    #[serde(default)]
    pub items: Vec<HashMap<String, AttributeValue>>,
    /// Pagination token, if more items exist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_token: Option<String>,
}

/// Single statement request inside `BatchExecuteStatement`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BatchStatementRequest {
    /// PartiQL statement.
    pub statement: String,
    /// Optional positional `?` parameters.
    #[serde(default)]
    pub parameters: Vec<AttributeValue>,
    /// Optional strong consistency flag.
    #[serde(default)]
    pub consistent_read: Option<bool>,
}

/// Wire input for `DynamoDB_20120810.BatchExecuteStatement`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BatchExecuteStatementInput {
    /// Up to 25 statements to execute.
    #[serde(default)]
    pub statements: Vec<BatchStatementRequest>,
}

/// Error entry inside a `BatchStatementResponse`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BatchStatementError {
    /// Error code.
    pub code: String,
    /// Error message.
    pub message: String,
}

/// Per-statement response inside `BatchExecuteStatementOutput`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BatchStatementResponse {
    /// Table name targeted by the statement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table_name: Option<String>,
    /// Returned item (for single-item SELECT/UPDATE/DELETE).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<HashMap<String, AttributeValue>>,
    /// Error if this statement failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<BatchStatementError>,
}

/// Wire output for `DynamoDB_20120810.BatchExecuteStatement`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BatchExecuteStatementOutput {
    /// Ordered responses matching input statements.
    #[serde(default)]
    pub responses: Vec<BatchStatementResponse>,
}

#[derive(Debug, Clone)]
enum WhereCond {
    Eq(String, AttributeValue),
    Ne(String, AttributeValue),
    Lt(String, AttributeValue),
    Le(String, AttributeValue),
    Gt(String, AttributeValue),
    Ge(String, AttributeValue),
    Between(String, AttributeValue, AttributeValue),
    BeginsWith(String, String),
    Contains(String, AttributeValue),
    IsMissing(String),
    IsNotMissing(String),
    In(String, Vec<AttributeValue>),
}

/// Execute a single PartiQL statement against `provider`.
#[allow(clippy::needless_pass_by_value)]
pub fn execute_statement(
    provider: &RustackDynamoDB,
    input: ExecuteStatementInput,
) -> Result<ExecuteStatementOutput, DynamoDBError> {
    let stmt = input.statement.trim().trim_end_matches(';').trim();
    if stmt.is_empty() {
        return Err(DynamoDBError::validation("Statement must not be empty"));
    }
    for parameter in &input.parameters {
        validate_numbers_in_value(parameter)?;
    }
    let upper = stmt.to_ascii_uppercase();
    let mut param_idx = 0usize;

    if upper.starts_with("SELECT ") {
        exec_select(
            provider,
            stmt,
            &input.parameters,
            &mut param_idx,
            input.consistent_read,
            input.limit,
        )
    } else if upper.starts_with("INSERT ") {
        exec_insert(provider, stmt, &input.parameters, &mut param_idx)
    } else if upper.starts_with("UPDATE ") {
        exec_update(provider, stmt, &input.parameters, &mut param_idx)
    } else if upper.starts_with("DELETE ") {
        exec_delete(provider, stmt, &input.parameters, &mut param_idx)
    } else {
        Err(DynamoDBError::validation(format!(
            "Unsupported PartiQL statement: {stmt}"
        )))
    }
}

/// Execute a batch of up to 25 PartiQL statements.
pub fn batch_execute_statement(
    provider: &RustackDynamoDB,
    input: BatchExecuteStatementInput,
) -> Result<BatchExecuteStatementOutput, DynamoDBError> {
    if input.statements.is_empty() || input.statements.len() > 25 {
        return Err(DynamoDBError::validation(
            "BatchExecuteStatement requires between 1 and 25 statements",
        ));
    }
    let mut responses = Vec::with_capacity(input.statements.len());
    for req in input.statements {
        let table_hint = extract_table_hint(&req.statement);
        match execute_statement(
            provider,
            ExecuteStatementInput {
                statement: req.statement,
                parameters: req.parameters,
                consistent_read: req.consistent_read,
                limit: None,
                next_token: None,
            },
        ) {
            Ok(out) => responses.push(BatchStatementResponse {
                table_name: table_hint,
                item: out.items.into_iter().next(),
                error: None,
            }),
            Err(err) => responses.push(BatchStatementResponse {
                table_name: table_hint,
                item: None,
                error: Some(BatchStatementError {
                    code: err.code.as_str().to_owned(),
                    message: err.message,
                }),
            }),
        }
    }
    Ok(BatchExecuteStatementOutput { responses })
}

/// One statement inside `DynamoDB_20120810.ExecuteTransaction`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ParameterizedStatement {
    /// PartiQL statement (`SELECT`, `INSERT`, `UPDATE`, `DELETE`).
    pub statement: String,
    /// Positional `?` parameters.
    #[serde(default)]
    pub parameters: Vec<AttributeValue>,
}

/// Wire input for `DynamoDB_20120810.ExecuteTransaction`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExecuteTransactionInput {
    /// Ordered list of 1..=100 PartiQL statements to execute atomically.
    pub transact_statements: Vec<ParameterizedStatement>,
    /// Optional idempotency token.
    #[serde(default)]
    pub client_request_token: Option<String>,
}

/// Per-statement response inside `ExecuteTransactionOutput`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ItemResponse {
    /// Returned item (populated for `SELECT` statements).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<HashMap<String, AttributeValue>>,
}

/// Wire output for `DynamoDB_20120810.ExecuteTransaction`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExecuteTransactionOutput {
    /// One response per input statement.
    pub responses: Vec<ItemResponse>,
}

/// Execute up to 100 PartiQL statements atomically.
///
/// Captures a lightweight in-memory snapshot of every referenced table's items
/// prior to mutation; if any statement fails, all mutations across all tables
/// are rolled back atomically and `TransactionCanceledException` is returned.
pub fn execute_transaction(
    provider: &RustackDynamoDB,
    input: ExecuteTransactionInput,
) -> Result<ExecuteTransactionOutput, DynamoDBError> {
    if input.transact_statements.is_empty() || input.transact_statements.len() > 100 {
        return Err(DynamoDBError::validation(
            "ExecuteTransaction requires between 1 and 100 TransactStatements",
        ));
    }

    // Snapshot every referenced table so any mid-transaction failure rolls back cleanly.
    let mut snapshots: HashMap<String, Vec<HashMap<String, AttributeValue>>> = HashMap::new();
    for stmt in &input.transact_statements {
        if let Some(table_name) = extract_table_hint(&stmt.statement)
            && !snapshots.contains_key(&table_name)
            && let Some(table) = provider.state.get_table(&table_name)
        {
            let (items, _) = table.storage.scan(None, None, None, None)?;
            snapshots.insert(table_name, items);
        }
    }

    let mut responses = Vec::with_capacity(input.transact_statements.len());
    for (idx, req) in input.transact_statements.into_iter().enumerate() {
        match execute_statement(
            provider,
            ExecuteStatementInput {
                statement: req.statement,
                parameters: req.parameters,
                consistent_read: Some(true),
                limit: None,
                next_token: None,
            },
        ) {
            Ok(out) => responses.push(ItemResponse {
                item: out.items.into_iter().next(),
            }),
            Err(err) => {
                // Roll back all mutated tables to their pre-transaction items via provider ops
                // so secondary indexes (GSI/LSI) stay completely consistent.
                for (table_name, original_items) in snapshots {
                    if let Some(table) = provider.state.get_table(&table_name) {
                        let key_attrs: Vec<String> = {
                            let mut ks = vec![table.key_schema.partition_key.name.clone()];
                            if let Some(ref sk) = table.key_schema.sort_key {
                                ks.push(sk.name.clone());
                            }
                            ks
                        };
                        let (current, _) = table.storage.scan(None, None, None, None)?;
                        for item in current {
                            let mut key = HashMap::new();
                            for k in &key_attrs {
                                if let Some(v) = item.get(k) {
                                    key.insert(k.clone(), v.clone());
                                }
                            }
                            let _ = provider.handle_delete_item(DeleteItemInput {
                                table_name: table_name.clone(),
                                key,
                                ..Default::default()
                            });
                        }
                        for item in original_items {
                            let _ = provider.handle_put_item(PutItemInput {
                                table_name: table_name.clone(),
                                item,
                                ..Default::default()
                            });
                        }
                    }
                }
                return Err(DynamoDBError::with_message(
                    rustack_dynamodb_model::error::DynamoDBErrorCode::TransactionCanceledException,
                    format!(
                        "Transaction cancelled at statement {idx}: {} ({})",
                        err.message,
                        err.code.as_str()
                    ),
                ));
            }
        }
    }

    Ok(ExecuteTransactionOutput { responses })
}

fn extract_table_hint(stmt: &str) -> Option<String> {
    let upper = stmt.to_ascii_uppercase();
    for kw in [" FROM ", " INTO ", "UPDATE "] {
        if let Some(pos) = upper.find(kw) {
            let after = stmt[pos + kw.len()..].trim_start();
            let raw = after
                .split(|c: char| c.is_whitespace() || c == ';')
                .next()
                .unwrap_or("");
            let cleaned = unquote_ident(raw.split('.').next().unwrap_or(raw));
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

fn exec_select(
    provider: &RustackDynamoDB,
    stmt: &str,
    params: &[AttributeValue],
    param_idx: &mut usize,
    consistent_read: Option<bool>,
    limit: Option<i32>,
) -> Result<ExecuteStatementOutput, DynamoDBError> {
    let from_pos = find_keyword_ci(stmt, "FROM")
        .ok_or_else(|| DynamoDBError::validation("SELECT statement missing FROM clause"))?;
    let proj_str = stmt["SELECT".len()..from_pos].trim();
    let after_from = stmt[from_pos + "FROM".len()..].trim();

    let (table_spec, where_str, order_by) =
        if let Some(where_pos) = find_keyword_ci(after_from, "WHERE") {
            let t = after_from[..where_pos].trim();
            let w_full = after_from[where_pos + "WHERE".len()..].trim();
            if let Some(order_pos) = find_keyword_ci(w_full, "ORDER BY") {
                let w = w_full[..order_pos].trim();
                let o = w_full[order_pos + "ORDER BY".len()..].trim();
                (t, Some(w), parse_order_by(o))
            } else {
                (t, Some(w_full), None)
            }
        } else if let Some(order_pos) = find_keyword_ci(after_from, "ORDER BY") {
            let t = after_from[..order_pos].trim();
            let o = after_from[order_pos + "ORDER BY".len()..].trim();
            (t, None, parse_order_by(o))
        } else {
            (after_from, None, None)
        };

    let (table_name, index_name) = parse_table_and_index(table_spec)?;
    let conds = match where_str {
        Some(w) if !w.is_empty() => parse_where_clause(w, params, param_idx)?,
        _ => Vec::new(),
    };

    // Fast path: if all WHERE conditions are exact `=` matching the primary key on the base table,
    // use O(1) `handle_get_item` instead of scanning.
    let mut items: Vec<HashMap<String, AttributeValue>> = if index_name.is_none()
        && !conds.is_empty()
        && conds.iter().all(|c| matches!(c, WhereCond::Eq(_, _)))
        && let Ok(table_desc) =
            provider.handle_describe_table(rustack_dynamodb_model::input::DescribeTableInput {
                table_name: table_name.clone(),
            })
        && let Some(key_schema) = table_desc.table.as_ref().map(|t| &t.key_schema)
        && conds.len() == key_schema.len()
        && key_schema.iter().all(|ks| {
            conds
                .iter()
                .any(|c| matches!(c, WhereCond::Eq(k, _) if k == &ks.attribute_name))
        }) {
        let mut key = HashMap::with_capacity(conds.len());
        for c in &conds {
            if let WhereCond::Eq(k, v) = c {
                key.insert(k.clone(), v.clone());
            }
        }
        let got = provider.handle_get_item(GetItemInput {
            table_name: table_name.clone(),
            key,
            consistent_read,
            ..Default::default()
        })?;
        got.item.into_iter().collect()
    } else {
        let scanned = provider.handle_scan(ScanInput {
            table_name: table_name.clone(),
            index_name,
            consistent_read,
            ..Default::default()
        })?;
        scanned
            .items
            .unwrap_or_default()
            .into_iter()
            .filter(|item| conds.iter().all(|c| eval_where_cond(c, item)))
            .collect()
    };

    if let Some((ref col, desc)) = order_by {
        items.sort_by(|a, b| {
            let ord = cmp_attr_opt(a.get(col), b.get(col));
            if desc { ord.reverse() } else { ord }
        });
    }

    if let Some(lim) = limit
        && lim >= 0
    {
        items.truncate(usize::try_from(lim).unwrap_or(items.len()));
    }

    if proj_str != "*" {
        let cols: Vec<String> = proj_str
            .split(',')
            .map(|c| unquote_ident(c.trim()))
            .filter(|c| !c.is_empty())
            .collect();
        for item in &mut items {
            item.retain(|k, _| cols.iter().any(|c| c == k));
        }
    }

    Ok(ExecuteStatementOutput {
        items,
        next_token: None,
    })
}

fn parse_order_by(raw: &str) -> Option<(String, bool)> {
    let mut parts = raw.split_whitespace();
    let col = unquote_ident(parts.next()?);
    if col.is_empty() {
        return None;
    }
    let desc = parts
        .next()
        .is_some_and(|dir| dir.eq_ignore_ascii_case("DESC"));
    Some((col, desc))
}

fn cmp_attr_opt(a: Option<&AttributeValue>, b: Option<&AttributeValue>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(AttributeValue::N(na)), Some(AttributeValue::N(nb))) => {
            compare_number_strings(na, nb)
        }
        (Some(AttributeValue::S(sa)), Some(AttributeValue::S(sb))) => sa.cmp(sb),
        (Some(AttributeValue::Bool(ba)), Some(AttributeValue::Bool(bb))) => ba.cmp(bb),
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, Some(_)) => std::cmp::Ordering::Less,
        _ => std::cmp::Ordering::Equal,
    }
}

fn exec_insert(
    provider: &RustackDynamoDB,
    stmt: &str,
    params: &[AttributeValue],
    param_idx: &mut usize,
) -> Result<ExecuteStatementOutput, DynamoDBError> {
    let into_pos = find_keyword_ci(stmt, "INTO")
        .ok_or_else(|| DynamoDBError::validation("INSERT statement missing INTO"))?;
    let val_pos = find_keyword_ci(stmt, "VALUE")
        .ok_or_else(|| DynamoDBError::validation("INSERT statement missing VALUE"))?;
    let table_name = unquote_ident(stmt[into_pos + "INTO".len()..val_pos].trim());
    let val_str = stmt[val_pos + "VALUE".len()..].trim();
    let item = parse_partiql_object(val_str, params, param_idx)?;

    // AWS PartiQL INSERT rejects overwriting an existing item with the same key.
    let mut condition_expression = None;
    let mut expression_attribute_names = HashMap::new();
    if let Ok(desc) =
        provider.handle_describe_table(rustack_dynamodb_model::input::DescribeTableInput {
            table_name: table_name.clone(),
        })
        && let Some(pk) = desc
            .table
            .as_ref()
            .and_then(|t| t.key_schema.first())
            .map(|k| k.attribute_name.clone())
    {
        expression_attribute_names.insert("#__pk".to_owned(), pk);
        condition_expression = Some("attribute_not_exists(#__pk)".to_owned());
    }

    provider.handle_put_item(PutItemInput {
        table_name,
        item,
        condition_expression,
        expression_attribute_names,
        ..Default::default()
    })?;
    Ok(ExecuteStatementOutput::default())
}

#[allow(clippy::too_many_lines)]
fn exec_update(
    provider: &RustackDynamoDB,
    stmt: &str,
    params: &[AttributeValue],
    param_idx: &mut usize,
) -> Result<ExecuteStatementOutput, DynamoDBError> {
    let after_update = stmt["UPDATE".len()..].trim();
    let where_pos = find_keyword_ci(after_update, "WHERE")
        .ok_or_else(|| DynamoDBError::validation("UPDATE statement missing WHERE"))?;
    let before_where = after_update[..where_pos].trim();
    let set_pos = find_keyword_ci(before_where, "SET");
    let remove_pos = find_keyword_ci(before_where, "REMOVE");
    let first_action_pos = match (set_pos, remove_pos) {
        (Some(s), Some(r)) => s.min(r),
        (Some(s), None) => s,
        (None, Some(r)) => r,
        (None, None) => {
            return Err(DynamoDBError::validation(
                "UPDATE statement missing SET or REMOVE",
            ));
        }
    };

    let table_name = unquote_ident(before_where[..first_action_pos].trim());
    let set_clause = set_pos.map(|sp| {
        let end = remove_pos
            .filter(|&rp| rp > sp)
            .unwrap_or(before_where.len());
        before_where[sp + "SET".len()..end].trim()
    });
    let remove_clause = remove_pos.map(|rp| {
        let end = set_pos.filter(|&sp| sp > rp).unwrap_or(before_where.len());
        before_where[rp + "REMOVE".len()..end].trim()
    });

    let mut where_clause = after_update[where_pos + "WHERE".len()..].trim();
    let mut return_values = None;
    if let Some(ret_pos) = find_keyword_ci(where_clause, "RETURNING") {
        let ret_spec = where_clause[ret_pos + "RETURNING".len()..]
            .trim()
            .to_ascii_uppercase();
        if ret_spec.contains("ALL NEW") {
            return_values = Some(ReturnValue::AllNew);
        } else if ret_spec.contains("ALL OLD") {
            return_values = Some(ReturnValue::AllOld);
        }
        where_clause = where_clause[..ret_pos].trim();
    }

    let mut expr_attr_names = HashMap::new();
    let mut expr_attr_values = HashMap::new();
    let mut clauses = Vec::new();
    let mut name_idx = 0usize;

    if let Some(sc) = set_clause
        && !sc.is_empty()
    {
        let mut set_parts = Vec::new();
        for assign in split_top_level(sc, ',') {
            let assign = assign.trim();
            if assign.is_empty() {
                continue;
            }
            let Some((lhs, rhs)) = assign.split_once('=') else {
                return Err(DynamoDBError::validation(format!(
                    "Invalid SET assignment in UPDATE: {assign}"
                )));
            };
            let attr = unquote_ident(lhs.trim());
            let val = parse_value_expr(rhs.trim(), params, param_idx)?;
            let n_key = format!("#p{name_idx}");
            let v_key = format!(":v{name_idx}");
            name_idx += 1;
            set_parts.push(format!("{n_key} = {v_key}"));
            expr_attr_names.insert(n_key, attr);
            expr_attr_values.insert(v_key, val);
        }
        if !set_parts.is_empty() {
            clauses.push(format!("SET {}", set_parts.join(", ")));
        }
    }

    if let Some(rc) = remove_clause
        && !rc.is_empty()
    {
        let mut remove_parts = Vec::new();
        for item in split_top_level(rc, ',') {
            let attr = unquote_ident(item.trim());
            if attr.is_empty() {
                continue;
            }
            let n_key = format!("#p{name_idx}");
            name_idx += 1;
            remove_parts.push(n_key.clone());
            expr_attr_names.insert(n_key, attr);
        }
        if !remove_parts.is_empty() {
            clauses.push(format!("REMOVE {}", remove_parts.join(", ")));
        }
    }

    let conds = parse_where_clause(where_clause, params, param_idx)?;
    let mut key = HashMap::new();
    for c in conds {
        if let WhereCond::Eq(k, v) = c {
            key.insert(k, v);
        }
    }

    let out = provider.handle_update_item(UpdateItemInput {
        table_name,
        key,
        update_expression: Some(clauses.join(" ")),
        expression_attribute_names: expr_attr_names,
        expression_attribute_values: expr_attr_values,
        return_values,
        ..Default::default()
    })?;
    let items = if out.attributes.is_empty() {
        Vec::new()
    } else {
        vec![out.attributes]
    };
    Ok(ExecuteStatementOutput {
        items,
        next_token: None,
    })
}

fn exec_delete(
    provider: &RustackDynamoDB,
    stmt: &str,
    params: &[AttributeValue],
    param_idx: &mut usize,
) -> Result<ExecuteStatementOutput, DynamoDBError> {
    let from_pos = find_keyword_ci(stmt, "FROM")
        .ok_or_else(|| DynamoDBError::validation("DELETE statement missing FROM"))?;
    let where_pos = find_keyword_ci(stmt, "WHERE")
        .ok_or_else(|| DynamoDBError::validation("DELETE statement missing WHERE"))?;
    let table_name = unquote_ident(stmt[from_pos + "FROM".len()..where_pos].trim());
    let mut where_clause = stmt[where_pos + "WHERE".len()..].trim();
    let mut return_values = None;
    if let Some(ret_pos) = find_keyword_ci(where_clause, "RETURNING") {
        let ret_spec = where_clause[ret_pos + "RETURNING".len()..]
            .trim()
            .to_ascii_uppercase();
        if ret_spec.contains("ALL OLD") {
            return_values = Some(ReturnValue::AllOld);
        }
        where_clause = where_clause[..ret_pos].trim();
    }
    let conds = parse_where_clause(where_clause, params, param_idx)?;
    let mut key = HashMap::new();
    for c in conds {
        if let WhereCond::Eq(k, v) = c {
            key.insert(k, v);
        }
    }
    let out = provider.handle_delete_item(DeleteItemInput {
        table_name,
        key,
        return_values,
        ..Default::default()
    })?;
    let items = if out.attributes.is_empty() {
        Vec::new()
    } else {
        vec![out.attributes]
    };
    Ok(ExecuteStatementOutput {
        items,
        next_token: None,
    })
}

fn parse_table_and_index(spec: &str) -> Result<(String, Option<String>), DynamoDBError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in spec.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '.' if !in_quotes => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    let table = parts
        .first()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DynamoDBError::validation("Missing table name in PartiQL statement"))?;
    let index = parts
        .get(1)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok((table, index))
}

fn parse_where_clause(
    clause: &str,
    params: &[AttributeValue],
    param_idx: &mut usize,
) -> Result<Vec<WhereCond>, DynamoDBError> {
    let mut conds = Vec::new();
    let raw_parts = split_keyword_ci(clause, "AND");
    let mut idx = 0usize;
    while idx < raw_parts.len() {
        let part = raw_parts[idx].trim();
        idx += 1;
        if part.is_empty() {
            continue;
        }
        let upper = part.to_ascii_uppercase();
        if let Some(btw_pos) = find_keyword_ci(part, "BETWEEN") {
            let attr = unquote_ident(part[..btw_pos].trim());
            let low_raw = part[btw_pos + "BETWEEN".len()..].trim();
            let Some(high_raw) = raw_parts.get(idx).map(|s| s.trim()) else {
                return Err(DynamoDBError::validation(
                    "BETWEEN predicate requires AND <upper>",
                ));
            };
            idx += 1;
            let low = parse_value_expr(low_raw, params, param_idx)?;
            let high = parse_value_expr(high_raw, params, param_idx)?;
            conds.push(WhereCond::Between(attr, low, high));
        } else if upper.starts_with("CONTAINS(") && part.ends_with(')') {
            let inner = &part["CONTAINS(".len()..part.len() - 1];
            let args = split_top_level(inner, ',');
            if args.len() != 2 {
                return Err(DynamoDBError::validation("CONTAINS requires 2 arguments"));
            }
            let attr = unquote_ident(args[0].trim());
            let val = parse_value_expr(args[1].trim(), params, param_idx)?;
            conds.push(WhereCond::Contains(attr, val));
        } else if upper.ends_with(" IS NOT MISSING") {
            let attr = unquote_ident(part[..part.len() - " IS NOT MISSING".len()].trim());
            conds.push(WhereCond::IsNotMissing(attr));
        } else if upper.ends_with(" IS MISSING") {
            let attr = unquote_ident(part[..part.len() - " IS MISSING".len()].trim());
            conds.push(WhereCond::IsMissing(attr));
        } else if upper.starts_with("BEGINS_WITH(") && part.ends_with(')') {
            let inner = &part["BEGINS_WITH(".len()..part.len() - 1];
            let args = split_top_level(inner, ',');
            if args.len() != 2 {
                return Err(DynamoDBError::validation(
                    "BEGINS_WITH requires 2 arguments",
                ));
            }
            let attr = unquote_ident(args[0].trim());
            let val = parse_value_expr(args[1].trim(), params, param_idx)?;
            let AttributeValue::S(prefix) = val else {
                return Err(DynamoDBError::validation(
                    "BEGINS_WITH prefix must be string",
                ));
            };
            conds.push(WhereCond::BeginsWith(attr, prefix));
        } else if let Some(in_pos) = find_keyword_ci(part, "IN") {
            let attr = unquote_ident(part[..in_pos].trim());
            let list_raw = part[in_pos + "IN".len()..].trim();
            let inner = list_raw
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .or_else(|| list_raw.strip_prefix('(').and_then(|s| s.strip_suffix(')')))
                .ok_or_else(|| DynamoDBError::validation("IN requires [...] or (...) list"))?;
            let mut vals = Vec::new();
            for elem in split_top_level(inner, ',') {
                vals.push(parse_value_expr(elem.trim(), params, param_idx)?);
            }
            conds.push(WhereCond::In(attr, vals));
        } else if let Some((lhs, rhs)) = part.split_once("<>").or_else(|| part.split_once("!=")) {
            let attr = unquote_ident(lhs.trim());
            let val = parse_value_expr(rhs.trim(), params, param_idx)?;
            conds.push(WhereCond::Ne(attr, val));
        } else if let Some((lhs, rhs)) = part.split_once(">=") {
            let attr = unquote_ident(lhs.trim());
            let val = parse_value_expr(rhs.trim(), params, param_idx)?;
            conds.push(WhereCond::Ge(attr, val));
        } else if let Some((lhs, rhs)) = part.split_once("<=") {
            let attr = unquote_ident(lhs.trim());
            let val = parse_value_expr(rhs.trim(), params, param_idx)?;
            conds.push(WhereCond::Le(attr, val));
        } else if let Some((lhs, rhs)) = part.split_once('>') {
            let attr = unquote_ident(lhs.trim());
            let val = parse_value_expr(rhs.trim(), params, param_idx)?;
            conds.push(WhereCond::Gt(attr, val));
        } else if let Some((lhs, rhs)) = part.split_once('<') {
            let attr = unquote_ident(lhs.trim());
            let val = parse_value_expr(rhs.trim(), params, param_idx)?;
            conds.push(WhereCond::Lt(attr, val));
        } else if let Some((lhs, rhs)) = part.split_once('=') {
            let attr = unquote_ident(lhs.trim());
            let val = parse_value_expr(rhs.trim(), params, param_idx)?;
            conds.push(WhereCond::Eq(attr, val));
        } else {
            return Err(DynamoDBError::validation(format!(
                "Unsupported WHERE predicate: {part}"
            )));
        }
    }
    Ok(conds)
}

fn eval_where_cond(cond: &WhereCond, item: &HashMap<String, AttributeValue>) -> bool {
    match cond {
        WhereCond::Eq(attr, expected) => item.get(attr) == Some(expected),
        WhereCond::Ne(attr, forbidden) => item.get(attr) != Some(forbidden),
        WhereCond::Lt(attr, rhs) => item
            .get(attr)
            .is_some_and(|lhs| cmp_attr_same_type(lhs, rhs) == Some(std::cmp::Ordering::Less)),
        WhereCond::Le(attr, rhs) => item.get(attr).is_some_and(|lhs| {
            matches!(
                cmp_attr_same_type(lhs, rhs),
                Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
            )
        }),
        WhereCond::Gt(attr, rhs) => item
            .get(attr)
            .is_some_and(|lhs| cmp_attr_same_type(lhs, rhs) == Some(std::cmp::Ordering::Greater)),
        WhereCond::Ge(attr, rhs) => item.get(attr).is_some_and(|lhs| {
            matches!(
                cmp_attr_same_type(lhs, rhs),
                Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
            )
        }),
        WhereCond::Between(attr, low, high) => item.get(attr).is_some_and(|lhs| {
            matches!(
                cmp_attr_same_type(lhs, low),
                Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
            ) && matches!(
                cmp_attr_same_type(lhs, high),
                Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
            )
        }),
        WhereCond::BeginsWith(attr, prefix) => matches!(
            item.get(attr),
            Some(AttributeValue::S(s)) if s.starts_with(prefix)
        ),
        WhereCond::Contains(attr, needle) => match (item.get(attr), needle) {
            (Some(AttributeValue::S(hay)), AttributeValue::S(sub)) => hay.contains(sub.as_str()),
            (Some(AttributeValue::Ss(set)), AttributeValue::S(s)) => set.contains(s),
            (Some(AttributeValue::Ns(set)), AttributeValue::N(n)) => set.contains(n),
            (Some(AttributeValue::Bs(set)), AttributeValue::B(b)) => set.contains(b),
            (Some(AttributeValue::L(list)), val) => list.iter().any(|e| e == val),
            _ => false,
        },
        WhereCond::IsMissing(attr) => !item.contains_key(attr),
        WhereCond::IsNotMissing(attr) => item.contains_key(attr),
        WhereCond::In(attr, list) => item
            .get(attr)
            .is_some_and(|actual| list.iter().any(|cand| cand == actual)),
    }
}

fn cmp_attr_same_type(a: &AttributeValue, b: &AttributeValue) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (AttributeValue::N(na), AttributeValue::N(nb)) => Some(compare_number_strings(na, nb)),
        (AttributeValue::S(sa), AttributeValue::S(sb)) => Some(sa.cmp(sb)),
        (AttributeValue::B(ba), AttributeValue::B(bb)) => Some(ba.cmp(bb)),
        _ => None,
    }
}

fn parse_partiql_object(
    raw: &str,
    params: &[AttributeValue],
    param_idx: &mut usize,
) -> Result<HashMap<String, AttributeValue>, DynamoDBError> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| DynamoDBError::validation("PartiQL object must be enclosed in {...}"))?;
    let mut map = HashMap::new();
    for entry in split_top_level(inner, ',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((k_raw, v_raw)) = split_once_outside_quotes(entry, ':') else {
            return Err(DynamoDBError::validation(format!(
                "Invalid object entry in PartiQL VALUE: {entry}"
            )));
        };
        let key = unquote_ident(k_raw.trim());
        let val = parse_value_expr(v_raw.trim(), params, param_idx)?;
        map.insert(key, val);
    }
    Ok(map)
}

fn parse_value_expr(
    raw: &str,
    params: &[AttributeValue],
    param_idx: &mut usize,
) -> Result<AttributeValue, DynamoDBError> {
    let s = raw.trim();
    if s == "?" {
        let Some(param) = params.get(*param_idx) else {
            return Err(DynamoDBError::validation(
                "Insufficient Parameters for PartiQL `?` placeholder",
            ));
        };
        *param_idx += 1;
        return Ok(param.clone());
    }
    if (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
        || (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
    {
        return Ok(AttributeValue::S(s[1..s.len() - 1].replace("''", "'")));
    }
    if s.eq_ignore_ascii_case("true") {
        return Ok(AttributeValue::Bool(true));
    }
    if s.eq_ignore_ascii_case("false") {
        return Ok(AttributeValue::Bool(false));
    }
    if s.eq_ignore_ascii_case("null") {
        return Ok(AttributeValue::Null(true));
    }
    if s.starts_with('{') && s.ends_with('}') {
        return Ok(AttributeValue::M(parse_partiql_object(
            s, params, param_idx,
        )?));
    }
    if s.starts_with('[') && s.ends_with(']') {
        let inner = &s[1..s.len() - 1];
        let mut list = Vec::new();
        for elem in split_top_level(inner, ',') {
            if !elem.trim().is_empty() {
                list.push(parse_value_expr(elem.trim(), params, param_idx)?);
            }
        }
        return Ok(AttributeValue::L(list));
    }
    if s.parse::<f64>().is_ok() {
        validate_number_string(s)?;
        return Ok(AttributeValue::N(s.to_owned()));
    }
    Err(DynamoDBError::validation(format!(
        "Unsupported PartiQL literal: {s}"
    )))
}

fn unquote_ident(raw: &str) -> String {
    let trimmed = raw.trim();
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn find_keyword_ci(haystack: &str, keyword: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let kw_upper = keyword.to_ascii_uppercase();
    let kw_len = kw_upper.len();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    let mut i = 0usize;
    while i + kw_len <= bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'(' | b'{' | b'[' if !in_single && !in_double => depth += 1,
            b')' | b'}' | b']' if !in_single && !in_double => depth = depth.saturating_sub(1),
            _ => {}
        }
        if !in_single && !in_double && depth == 0 {
            let before_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let after_ok = i + kw_len == bytes.len() || bytes[i + kw_len].is_ascii_whitespace();
            if before_ok && after_ok && haystack[i..i + kw_len].eq_ignore_ascii_case(&kw_upper) {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn split_keyword_ci<'a>(input: &'a str, keyword: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = input;
    while let Some(pos) = find_keyword_ci(rest, keyword) {
        out.push(&rest[..pos]);
        rest = &rest[pos + keyword.len()..];
    }
    out.push(rest);
    out
}

fn split_top_level(input: &str, delim: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '(' | '{' | '[' if !in_single && !in_double => depth += 1,
            ')' | '}' | ']' if !in_single && !in_double => depth = depth.saturating_sub(1),
            c if c == delim && !in_single && !in_double && depth == 0 => {
                out.push(&input[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&input[start..]);
    out
}

fn split_once_outside_quotes(input: &str, delim: char) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in input.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c == delim && !in_single && !in_double => {
                return Some((&input[..idx], &input[idx + c.len_utf8()..]));
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use rustack_dynamodb_model::input::CreateTableInput;

    use super::*;
    use crate::config::DynamoDBConfig;

    #[test]
    fn test_should_refuse_an_operand_that_is_not_a_number() {
        fn input<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
            serde_json::from_value(value).unwrap()
        }
        let ddb = RustackDynamoDB::new(DynamoDBConfig::default());
        ddb.handle_create_table(input(serde_json::json!({
            "TableName": "numbers",
            "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}],
            "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
            "BillingMode": "PAY_PER_REQUEST"
        })))
        .unwrap();
        let item = serde_json::json!({"pk": {"S": "a"}, "n": {"N": "0"}});
        ddb.handle_put_item(input(
            serde_json::json!({"TableName": "numbers", "Item": item}),
        ))
        .unwrap();

        for (operand, is_number) in [("NaN", false), ("inf", false), ("", false), ("0.0", true)] {
            for value in [
                serde_json::json!({"N": operand}),
                serde_json::json!({"L": [{"N": operand}]}),
            ] {
                let request = |extra: serde_json::Value| {
                    let mut request = serde_json::json!({
                        "TableName": "numbers",
                        "ExpressionAttributeValues": {":v": value}
                    });
                    request
                        .as_object_mut()
                        .unwrap()
                        .extend(extra.as_object().unwrap().clone());
                    request
                };
                let condition = "n = :v OR n <> :v";
                let key = serde_json::json!({"pk": {"S": "absent"}});
                let put = ddb.handle_put_item(input(request(
                    serde_json::json!({"Item": item, "ConditionExpression": condition}),
                )));
                let delete = ddb.handle_delete_item(input(request(
                    serde_json::json!({"Key": key, "ConditionExpression": "n <> :v OR attribute_not_exists(n)"}),
                )));
                let scan = ddb.handle_scan(input(request(
                    serde_json::json!({"FilterExpression": condition}),
                )));
                let mut by_key = request(serde_json::json!({
                    "KeyConditionExpression": "pk = :pk",
                    "FilterExpression": condition
                }));
                by_key["ExpressionAttributeValues"][":pk"] = serde_json::json!({"S": "a"});
                let query = ddb.handle_query(input(by_key));
                let select = execute_statement(
                    &ddb,
                    input(serde_json::json!({
                        "Statement": "SELECT * FROM \"numbers\" WHERE n = ?",
                        "Parameters": [value]
                    })),
                );
                assert_eq!(put.is_ok(), is_number, "put {value}");
                assert_eq!(delete.is_ok(), is_number, "delete {value}");
                assert_eq!(scan.is_ok(), is_number, "scan {value}");
                assert_eq!(query.is_ok(), is_number, "query {value}");
                assert_eq!(select.is_ok(), is_number, "select {value}");
            }
        }
        for literal in ["NaN", "inf"] {
            let statement = format!("SELECT * FROM \"numbers\" WHERE n = {literal}");
            let select =
                execute_statement(&ddb, input(serde_json::json!({"Statement": statement})));
            assert!(select.is_err(), "literal {literal}");
        }
    }

    #[test]
    fn test_should_execute_partiql_crud_and_batch_statements() {
        let ddb = RustackDynamoDB::new(DynamoDBConfig::default());
        let create_tbl: CreateTableInput = serde_json::from_value(serde_json::json!({
            "TableName": "users",
            "AttributeDefinitions": [{"AttributeName": "pk", "AttributeType": "S"}],
            "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}],
            "BillingMode": "PAY_PER_REQUEST"
        }))
        .unwrap();
        ddb.handle_create_table(create_tbl).unwrap();

        // INSERT with literal & positional parameter
        execute_statement(
            &ddb,
            ExecuteStatementInput {
                statement: "INSERT INTO \"users\" VALUE {'pk': 'u1', 'name': ?, 'score': 95}"
                    .to_owned(),
                parameters: vec![AttributeValue::S("Alice".to_owned())],
                ..Default::default()
            },
        )
        .unwrap();

        // SELECT by primary key (fast path)
        let sel = execute_statement(
            &ddb,
            ExecuteStatementInput {
                statement: "SELECT name, score FROM \"users\" WHERE pk = ?".to_owned(),
                parameters: vec![AttributeValue::S("u1".to_owned())],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(sel.items.len(), 1);
        assert_eq!(
            sel.items[0].get("name"),
            Some(&AttributeValue::S("Alice".to_owned()))
        );
        assert!(!sel.items[0].contains_key("pk"));

        // UPDATE with RETURNING ALL NEW
        let upd = execute_statement(
            &ddb,
            ExecuteStatementInput {
                statement: "UPDATE \"users\" SET score = 100 WHERE pk = 'u1' RETURNING ALL NEW *"
                    .to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            upd.items[0].get("score"),
            Some(&AttributeValue::N("100".to_owned()))
        );

        // BatchExecuteStatement
        let batch = batch_execute_statement(
            &ddb,
            BatchExecuteStatementInput {
                statements: vec![
                    BatchStatementRequest {
                        statement: "INSERT INTO \"users\" VALUE {'pk': 'u2', 'name': 'Bob'}"
                            .to_owned(),
                        ..Default::default()
                    },
                    BatchStatementRequest {
                        statement: "SELECT * FROM \"users\" WHERE pk = 'u2'".to_owned(),
                        ..Default::default()
                    },
                ],
            },
        )
        .unwrap();
        assert_eq!(batch.responses.len(), 2);
        assert!(batch.responses[0].error.is_none());
        assert_eq!(
            batch.responses[1].item.as_ref().unwrap().get("name"),
            Some(&AttributeValue::S("Bob".to_owned()))
        );

        // DELETE
        execute_statement(
            &ddb,
            ExecuteStatementInput {
                statement: "DELETE FROM \"users\" WHERE pk = 'u1'".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        let after = execute_statement(
            &ddb,
            ExecuteStatementInput {
                statement: "SELECT * FROM \"users\" WHERE pk = 'u1'".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(after.items.len(), 0);
    }
}
