//! Lock-free bounded compilation cache for `DynamoDB` expression ASTs.
//!
//! Hot workloads repeatedly evaluate the same condition, update, key-condition,
//! filter, and projection expressions with different `ExpressionAttributeValues`.
//! Caching parsed ASTs behind `Arc` eliminates redundant lexing, recursive-descent
//! parsing, and AST heap allocations on every request.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU64, Ordering},
};

use dashmap::DashMap;

use crate::expression::{
    ast::{AttributePath, Expr, UpdateExpr},
    parser::{ExpressionError, parse_condition, parse_projection, parse_update},
};

/// Maximum entries retained per expression cache table before clearing to bound RSS.
pub const MAX_EXPRESSION_CACHE_ENTRIES: usize = 4_096;

/// Snapshot of expression AST cache performance counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpressionCacheStats {
    /// Total cache hits across condition, update, and projection lookups.
    pub hits: u64,
    /// Total cache misses (fresh parses) across all three tables.
    pub misses: u64,
    /// Current number of cached condition/filter/key expressions.
    pub condition_entries: usize,
    /// Current number of cached update expressions.
    pub update_entries: usize,
    /// Current number of cached projection expressions.
    pub projection_entries: usize,
}

struct ExpressionAstCache {
    conditions: DashMap<String, Arc<Expr>>,
    updates: DashMap<String, Arc<UpdateExpr>>,
    projections: DashMap<String, Arc<[AttributePath]>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl ExpressionAstCache {
    fn new() -> Self {
        Self {
            conditions: DashMap::new(),
            updates: DashMap::new(),
            projections: DashMap::new(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn global() -> &'static Self {
        static CACHE: OnceLock<ExpressionAstCache> = OnceLock::new();
        CACHE.get_or_init(Self::new)
    }
}

/// Parse a `DynamoDB` condition, filter, or key-condition expression using the
/// lock-free bounded AST cache.
///
/// # Errors
/// Returns [`ExpressionError`] if `input` is syntactically invalid (parse errors
/// are never cached).
pub fn parse_condition_cached(input: &str) -> Result<Arc<Expr>, ExpressionError> {
    let cache = ExpressionAstCache::global();
    if let Some(entry) = cache.conditions.get(input) {
        cache.hits.fetch_add(1, Ordering::Relaxed);
        return Ok(Arc::clone(entry.value()));
    }
    cache.misses.fetch_add(1, Ordering::Relaxed);
    let parsed = Arc::new(parse_condition(input)?);
    if cache.conditions.len() >= MAX_EXPRESSION_CACHE_ENTRIES {
        cache.conditions.clear();
    }
    cache
        .conditions
        .insert(input.to_owned(), Arc::clone(&parsed));
    Ok(parsed)
}

/// Parse a `DynamoDB` update expression using the lock-free bounded AST cache.
///
/// # Errors
/// Returns [`ExpressionError`] if `input` is syntactically invalid.
pub fn parse_update_cached(input: &str) -> Result<Arc<UpdateExpr>, ExpressionError> {
    let cache = ExpressionAstCache::global();
    if let Some(entry) = cache.updates.get(input) {
        cache.hits.fetch_add(1, Ordering::Relaxed);
        return Ok(Arc::clone(entry.value()));
    }
    cache.misses.fetch_add(1, Ordering::Relaxed);
    let parsed = Arc::new(parse_update(input)?);
    if cache.updates.len() >= MAX_EXPRESSION_CACHE_ENTRIES {
        cache.updates.clear();
    }
    cache.updates.insert(input.to_owned(), Arc::clone(&parsed));
    Ok(parsed)
}

/// Parse a `DynamoDB` projection expression using the lock-free bounded AST cache.
///
/// # Errors
/// Returns [`ExpressionError`] if `input` is syntactically invalid.
pub fn parse_projection_cached(input: &str) -> Result<Arc<[AttributePath]>, ExpressionError> {
    let cache = ExpressionAstCache::global();
    if let Some(entry) = cache.projections.get(input) {
        cache.hits.fetch_add(1, Ordering::Relaxed);
        return Ok(Arc::clone(entry.value()));
    }
    cache.misses.fetch_add(1, Ordering::Relaxed);
    let parsed: Arc<[AttributePath]> = Arc::from(parse_projection(input)?);
    if cache.projections.len() >= MAX_EXPRESSION_CACHE_ENTRIES {
        cache.projections.clear();
    }
    cache
        .projections
        .insert(input.to_owned(), Arc::clone(&parsed));
    Ok(parsed)
}

/// Return a snapshot of live expression AST cache hit/miss and occupancy statistics.
#[must_use]
pub fn expression_cache_stats() -> ExpressionCacheStats {
    let cache = ExpressionAstCache::global();
    ExpressionCacheStats {
        hits: cache.hits.load(Ordering::Relaxed),
        misses: cache.misses.load(Ordering::Relaxed),
        condition_entries: cache.conditions.len(),
        update_entries: cache.updates.len(),
        projection_entries: cache.projections.len(),
    }
}

/// Clear all cached expression ASTs (used by tests or explicit memory reclamation).
pub fn clear_expression_cache() {
    let cache = ExpressionAstCache::global();
    cache.conditions.clear();
    cache.updates.clear();
    cache.projections.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_cache_condition_update_and_projection_asts() {
        let before = expression_cache_stats();
        let cond_src = "#status = :active AND #ver = :v1";
        let c1 = parse_condition_cached(cond_src).unwrap();
        let c2 = parse_condition_cached(cond_src).unwrap();
        assert!(Arc::ptr_eq(&c1, &c2));

        let upd_src = "SET #cnt = if_not_exists(#cnt, :z) + :one";
        let u1 = parse_update_cached(upd_src).unwrap();
        let u2 = parse_update_cached(upd_src).unwrap();
        assert!(Arc::ptr_eq(&u1, &u2));

        let proj_src = "pk, sk, payload.title";
        let p1 = parse_projection_cached(proj_src).unwrap();
        let p2 = parse_projection_cached(proj_src).unwrap();
        assert!(Arc::ptr_eq(&p1, &p2));

        let after = expression_cache_stats();
        assert!(after.hits >= before.hits + 3);
    }

    #[test]
    fn test_should_not_cache_invalid_expressions() {
        let err = parse_condition_cached("= :broken");
        assert!(err.is_err());
    }
}
