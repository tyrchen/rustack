## Summary

<!-- Briefly describe what changed and why. -->

## Non-Negotiable PR Gate: Full Lifecycle Closure (全量生命周期闭环)

Every PR that adds or modifies an AWS service, state store, background worker, or control-plane boundary **MUST** close all 9 lifecycle dimensions before merge. Incomplete lifecycle wiring is a **blocking review rejection**.

- [ ] **1. Canonical Typed Identity (`ServiceId`)**: Service uses `rustack_core::ServiceId` (no ad-hoc string lists); `ServiceId::descriptor()` declares protocol, statefulness, and lifecycle capabilities; `ServiceRouter::service_id()` implemented.
- [ ] **2. Validated Value Boundaries**: External inputs (ARNs, account IDs, regions, namespaces, snapshot names, receipt handles, tokens) are validated once at the boundary via typed newtypes (`Arn`, `AccountId`, `AwsRegion`, `NamespaceName`, `SnapshotName`, etc.) with explicit length/charset/range caps.
- [ ] **3. Readiness & Introspection**: Service is reported in `/_localstack/health`, `/_rustack/capabilities`, and `/_rustack/lifecycle` with `"closed": true` and zero `closureGaps`.
- [ ] **4. Full State Reset Closure**: Every stateful provider implements `reset()` and registers via `workers.register_resettable(ServiceId::..., ...)` so `POST /_rustack/admin/reset` leaves zero residual state.
- [ ] **5. Snapshot & Restore Closure**: Stateful data stores participate cleanly in hot snapshots (`/_rustack/snapshots/hot`) and/or cold snapshots (`--snapshot`) as declared in `LifecycleCapabilities`.
- [ ] **6. `SimClock` Determinism**: All TTLs, expirations, delays, schedules, and token lifetimes read `rustack_core::clock::global()` — never raw wall-clock `SystemTime::now()` / `Utc::now()` on expiration checks.
- [ ] **7. Chaos, Physics & Observability**: Requests flow through `FaultRegistry` (including resource-scoped rules where applicable), `PhysicsEngine`, Prometheus metrics, FinOps attribution, and W3C trace propagation.
- [ ] **8. Security & IAM Boundary**: Respects `--iam-mode enforce`, admin/read-only token authorization, `#![forbid(unsafe_code)]`, and no panics/unwraps on untrusted input.
- [ ] **9. Graceful Quiescence & Shutdown**: Any background task implements `BackgroundWorker` and is stopped + joined before snapshot export and on `SIGTERM` exit.

## Verification Evidence

- [ ] `make check-lifecycle` passed (0 closure gaps, all 5 contract tests green)
- [ ] `make test-e2e` passed (all orthogonal black-box E2E tests green)
- [ ] `cargo +nightly fmt` and `cargo clippy --all-targets -- -D warnings` passed with 0 warnings
- [ ] Affected crate unit tests passed (including regression tests for any fixed bug)
