# Architecture and Limitations

Module structure, concurrency model, and the implemented upgrade path. The full operator guide for AI agents is [`AGENTS.md`](../AGENTS.md).

## Module structure

```
src/
├── main.rs           Thin executable shim: tokio runtime → sap_for_agents::run()
├── lib.rs            Library root: module tree + `pub use` re-exports (domain dirs keep `crate::<module>` paths stable) + public entry re-export
├── bootstrap.rs      Composition root: .env → start the right mode per role (client/server/both)
│
│   ── Shared kernel ───────────────────────────────────────────
├── config.rs         Startup config: .env → AppConfig (connection params, listen address)
├── server_config.rs  Server-mode config: parses servers.toml (gateway/functions/webhooks)
├── settings.rs       Runtime hot settings (three tiers: hot / apply_on_system_rebuild / apply_on_restart; persisted to sap_gateway.toml)
├── error.rs          RfcError + semantic HTTP status codes mapped from SAP RC + JSON error body
├── version.rs        Version & capability self-description /api/version (local facts instant, SAP facts lazily cached)
├── string_utils.rs   UTF-8 ↔ UTF-16 (SAP UC) conversion
├── test_support.rs   In-process mock ADT fixture (#[cfg(test)]; available to every module's tests)
│
│   ── Runtime core (shared by business & HTTP layers) ────────
├── runtime.rs        SharedState, run_blocking bridge (timeout/retry), in-memory audit ring, RFC entry guard, drain state, rate limiter, read-only/runtime-mode switches, Prometheus recorder
│
│   ── sap/ — SAP protocol: FFI / connection / metadata / ADT ──
├── sap/ffi.rs        Minimal low-level C FFI bindings (sapnwrfc signatures + RFCTYPE/direction constants)
├── sap/connection.rs RfcConnection: open/close/fetch function/pull parameter metadata (unsafe impl Send)
├── sap/function.rs   RfcFunction/RfcTable/RfcRow: parameter read/write, table ops + ScalarReader trait
├── sap/pool.rs       RfcConnectionPool: multi-connection pool + auto-reconnect + acquire timeout
├── sap/metadata.rs   Function/DDIC metadata cache + live interface cache (FII, 15s TTL)
├── sap/discovery.rs  AI-facing metadata wrappers (RFC_FUNCTION_SEARCH / DDIF_FIELDINFO_GET / DOCU_GET; ENLFDIR fallback for func→group resolution)
├── sap/systems.rs    Multi-system: sap_systems.toml parsing + per-system handle (pool/ADT/metadata) + scope extractor + SYSID-conflict quarantine
├── sap/oauth_state.rs Persistence of the OAuth authorization_code refresh token
├── sap/adt.rs        ADT REST proxy /api/adt/**: passthrough with Basic auth + CSRF token/session handling (write methods retry once on 403)
├── sap/adt_caps.rs   ADT capability probes (GET /sap/bc/adt/discovery)
├── sap/dumps.rs      Structured ST22 analysis /api/dumps**: Atom feed parsing, (error type × program) grouping, /formatted text → header/termination point/call stack
├── sap/api.rs        Request/response DTOs (serde) + input validation
├── sap/rfc_server.rs Server mode: register with the Gateway + dispatch callbacks + webhook forwarding
│
│   ── gateway/ — HTTP face + gateway services ─────────────────
├── gateway/server.rs axum Router assembly + middleware (auth / rate limit / runtime guard / multi-system scope rewrite / default-deny read-only tiers)
├── gateway/server_functions.rs  Handler domain for function & DDIC endpoints (/api/functions/**, /api/ddic/**, source reads, /api/dumps/**)
├── gateway/server_objects.rs    Handler domain for object endpoints (/api/objects/**)
├── gateway/auth.rs   Bearer auth for /api/* (SAP_API_KEY + named tokens, constant-time compare); probes & doc pages always open
├── gateway/users.rs  Named-token permission model (multi-token + roles + system whitelists; sap_users.toml with atomic structured read/write)
├── gateway/policy.rs Per-system policy guardrails (server-enforced destination policy blocks)
├── gateway/audit.rs  Audit log file: every /api call with caller token name + SAP_AUDIT_EXCLUDE noise filter
├── gateway/registry.rs Cross-session API registry (local JSON; auto-registration + tombstones)
├── gateway/invoke_engine.rs RFC invocation engine: execute_invoke (fill → invoke → read) + system-aware execute_collect shell
├── gateway/invoke.rs Delivery port: POST /api/invokes/{alias} flat calls + drift guard (409 SIGNATURE_STALE)
├── gateway/setup.rs  Guided setup + runtime system management (test-connect → persist → hot-load) + OAuth authorize flow
├── gateway/ui/       Embedded web shell: home/setup/logs/docs pages (EN/ZH fragments) + shared design-system head (assets/tailwind_head.html)
│
│   ── objects/ — ABAP object write & navigation domain ────────
├── objects/model.rs · pipeline.rs   Write-orchestration core (lock → put source → unlock → activate in one request; tabl/stru = lock-free etag path)
├── objects/create.rs ADT-first creation + AI description gate (description required outside $TMP, lazy descriptions rejected)
├── objects/meta.rs   Object meta verbs (exists / locked / active / author / description)
├── objects/abap_doc.rs ABAP Doc short-text scan/upsert (method description gate)
├── objects/ddl_label.rs DDL @EndUserText.label extraction (description gate)
├── objects/method_source.rs Method-level source read/write
├── objects/navigate.rs where-used / outline / hierarchy / versions / context packaging / source grep / pretty-print
├── objects/explore.rs ADT quick search GET /api/objects/search + OpenSQL data preview POST /api/table/osql
├── objects/run.rs    Temporary ABAP execution POST /api/abap/run (throwaway classrun class: create → activate → run → delete)
├── objects/refactor.rs ADT refactoring (rename / extract method / change package)
├── objects/complete.rs ADT code completion
├── objects/delete_check.rs Deletion pre-checks
├── objects/compact_endpoints.rs Small high-value endpoint batch
│
│   ── quality/ · diagnostics/ — checks & observability ────────
├── quality/checks.rs ABAP Unit + ATC runners (create work item → fetch id → fetch results)
├── quality/quickfix.rs ATC quickfix evaluation & application
├── quality/cloud_readiness.rs Clean-Core / release-state checks
├── diagnostics/debug.rs Remote debugging face /api/debug/** (breakpoints / stack / variable read-write / stepping)
├── diagnostics/debug_session.rs Debug session carrier (own cookie jar + stateful headers; keeps the ICF context alive)
├── diagnostics/logpoints.rs Dynamic logpoints
├── diagnostics/traces.rs SAT runtime traces
│
│   ── transfer/ · repos/ · rap/ · cts/ · mcp/ — remaining domains
├── transfer/export.rs         Package export (abapGit-style zip + manifest)
├── transfer/export_object.rs  Single-object abapGit export (hybrid abapgit/native engine)
├── transfer/import.rs         Package import (dependency-ordered creation + two-phase activation + dry_run preflight)
├── transfer/import_object.rs  Single-object import (write pipeline + read-back verification)
├── repos/…           abapGit repos face: bridge.rs (SAP-side persistent bridge), repos_adt.rs, abapgit_xml.rs, plugins.rs (plugin foundation), thin_plugins.rs (thin-plugin ecosystem)
├── rap/…             RAP generation + service binding publish (rapgen.rs)
├── cts/…             CTS transport requests + unified transport diff (transport_diff.rs)
├── mcp/…             MCP tool server POST /mcp (hand-written JSON-RPC 2.0 subset, stateless Streamable HTTP; tools manifest + built-in prompts + thin-plugin tools)
├── openapi.rs        GET /openapi.json (data-driven spec + typed operations for published entries)
└── openapi-base.json OpenAPI 3.0.3 spec body (servers / version / auth scheme interpolated at runtime)
```

> Dependency direction (after the v0.25 restructure and the v1.0 domain-directory layout — 65 flat modules →
> 10 domain directories: `objects/` `sap/` `gateway/` `quality/` `diagnostics/` `repos/` `rap/` `cts/` `transfer/` `mcp/`,
> with `pub use` re-exports keeping `crate::<module>` paths unchanged): `business domain layer → runtime.rs → FFI/connection layer`;
> the `HTTP face layer` only assembles routes and middleware. The reverse dependency (business modules reaching
> back into the HTTP layer for `run_blocking`/`SharedState`) is gone — that was an inverted hierarchy.
> Since the lib/bin split, unit tests compile with the library, and the in-process mock ADT fixture
> (`test_support.rs`, `#[cfg(test)]`) is available to every module's tests.

## Concurrency model

```
[HTTP request N] ─▶ axum handler (async)
                  │
                  ├─▶ run_blocking ─▶ spawn_blocking ─▶ [pool grabs an idle connection] ─▶ RfcInvoke (FFI)
                  │   (runtime.rs)                     (pool.rs)                              │
                  └─◀──────── await JoinHandle ◀──────────────────────────────────────────────┘
```

- **`run_blocking_with_timeout` (`runtime.rs`)**: folds `spawn_blocking + with_connection + Join error mapping + tokio::time::timeout` into one place; shared by all RFC business handlers
- **Why `spawn_blocking`**: SAP calls are blocking FFI; running them directly on a tokio worker would stall the whole runtime
- **Connection pool (`pool.rs`)**: `RfcConnectionPool` maintains a set of reusable connections — pop when idle, borrow to execute, and on communication errors (RC=1/2/3/22) drop and auto-reconnect. `acquire` has a 120s total timeout cap, so it never hangs forever when the pool is exhausted
- **Why `unsafe impl Send` is needed**: `RfcConnection` holds raw pointers and is not Send; under `Mutex` serialization (each `with_connection` exclusively owns one connection), the NWRFC SDK permits the same connection to be used serially across threads, so it's sound
- **Pool size**: defaults to `SAP_POOL_SIZE=8`, adjustable in `.env`. A request grabs an idle connection from the pool and waits if none is free; on connection failure it auto-reconnects as needed
- **The `/api/adt/**` path bypasses the pool entirely**: it never touches the RFC FFI or the connection pool — it is a plain async HTTP passthrough to the ADT service (Basic auth + CSRF token/session management in `adt.rs`), sharing only the auth/rate-limit middleware with the RFC endpoints

## Upgrade path

| Need | Status / Direction |
|---|---|
| Authentication | ✅ Implemented (optional `SAP_API_KEY` Bearer auth, constant-time compare, `auth.rs`; probes & doc pages always open) |
| Connection-pool acquire timeout | ✅ Implemented (acquire cap = `min(120s, request timeout − grace)`; pool exhaustion fails fast with `503 POOL_EXHAUSTED` instead of outliving the request timeout) |
| Read table/structure outputs by true type | ✅ Implemented (with `FieldSpec.auto=true`, read as INT/FLOAT/INT8/Base64) |
| Semantic HTTP error codes | ✅ Implemented (maps SAP RC to 400/403/404/500/502/504; see the README [Error Handling](../README.md#4-error-handling) section) |
| HTTP input validation + DoS protection | ✅ Implemented (`validate_func_name` format/length, `max_len` clamping, `table_inputs` row-count upper bound, `table_outputs`/`read_return` output row cap of 10,000) |
| FFI handle defense | ✅ Implemented (null checks on OpenConnection/CreateFunction/AppendNewRow return values) |
| Namespaced function modules `/NS/NAME` | ✅ Implemented (validation + wildcard route dispatch, since v0.4.10) |
| ADT REST proxy | ✅ Implemented (`/api/adt/**` passthrough with automatic CSRF handling, since v0.4.11) |
| Structured ST22 analysis | ✅ Implemented (`/api/dumps` list/grouped/detail parsed from ADT — no more multi-hundred-KB raw texts; since v0.5.0) |
| ABAP code modification | ✅ Implemented (`PUT source` / `POST replace` / `POST syntax` / `GET source` / `POST create` / `DELETE` for prog/incl/class/intf/func/fugr/cds/tabl/stru/package — full lock→write→activate orchestration with dedicated stateful session (tabl/stru use the lock-free etag optimistic-concurrency path of source-based DDIC); ADT-first creation with RFC fallback, FM signatures writable via source (SEDI form) + `rfc_enabled` remote-enable; since v0.6.0) |
| Source dependency prologue | ✅ Implemented (`/api/functions/:name/source?prologue=true` inlines compact signatures of `CALL FUNCTION` targets; since v0.5.0) |
| Per-IP rate limiting | ✅ Implemented (optional `SAP_RATE_LIMIT_RPS`, `governor`-keyed limiter, 429 on excess) |
| Per-RFC execution timeout | ✅ Implemented (`run_blocking_with_timeout` wraps `spawn_blocking` with `tokio::time::timeout`; default 60s / `SAP_REQUEST_TIMEOUT_SECS`, per-request `timeout_secs`, 504 on timeout) |
| tRFC/qRFC | Not supported yet |
