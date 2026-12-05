# Architecture and Limitations

Module structure, concurrency model, and the implemented upgrade path. The full operator guide for AI agents is [`AGENTS.md`](../AGENTS.md).

## Module structure

```
src/
├── main.rs           Thin executable shim: tokio runtime → sap_for_agents::run()
├── lib.rs            Library root: module tree + public entry re-export
├── bootstrap.rs      Composition root: .env → start the right mode per role (client/server/both)
│
│   ── FFI / protocol layer ────────────────────────────────────
├── ffi.rs            Minimal low-level C FFI bindings (sapnwrfc signatures + RFCTYPE/direction constants)
├── string_utils.rs   UTF-8 ↔ UTF-16 (SAP UC) conversion
├── connection.rs     RfcConnection: open/close/fetch function/pull parameter metadata (unsafe impl Send)
│
│   ── Connection & metadata layer ─────────────────────────────
├── function.rs       RfcFunction/RfcTable/RfcRow: parameter read/write, table ops + ScalarReader trait
├── pool.rs           RfcConnectionPool: multi-connection pool + auto-reconnect + acquire timeout
├── metadata.rs       Function/DDIC metadata cache (RwLock; auto-discovers field lengths and types)
├── discovery.rs      AI-facing metadata wrappers (RFC_FUNCTION_SEARCH/DDIF_FIELDINFO_GET/DOCU_GET)
│
│   ── Systems & configuration layer ───────────────────────────
├── config.rs         Startup config: .env → AppConfig (connection params, listen address)
├── server_config.rs  Server-mode config: parses servers.toml (gateway/functions/webhooks)
├── systems.rs        Multi-system: sap_systems.toml parsing + per-system handle (pool/ADT/metadata) + scope extractor + SYSID-conflict quarantine
├── settings.rs       Runtime hot settings (three tiers: hot / apply_on_system_rebuild / apply_on_restart; persisted to sap_gateway.toml)
├── setup.rs          Guided setup: GET /api/setup → POST /api/setup/system (test-connect → persist → hot-load)
├── auth.rs           Optional Bearer-token auth for /api/* (SAP_API_KEY, constant-time compare); probes & doc pages always open
├── oauth_state.rs    Persistence of the OAuth authorization_code refresh token
├── error.rs          RfcError + semantic HTTP status codes mapped from SAP RC + JSON error body
├── version.rs        Version & capability self-description /api/version (local facts instant, SAP facts lazily cached)
│
│   ── Business domain layer ───────────────────────────────────
├── api.rs            Request/response DTOs (serde) + input validation
├── invoke_engine.rs  RFC invocation engine: execute_invoke (fill → invoke → read) + system-aware execute_collect shell
├── invoke.rs         Delivery port: POST /api/invokes/{alias} flat calls + drift guard (409 SIGNATURE_STALE)
├── registry.rs       Cross-session API registry (local JSON; auto-registration + tombstones)
├── openapi.rs        GET /openapi.json (data-driven spec + typed operations for published entries)
├── mcp.rs            MCP tool server POST /mcp (hand-written JSON-RPC 2.0 subset, stateless Streamable HTTP)
├── objects.rs        ABAP object write orchestration /api/objects**: lock → put → unlock → activate, all inside one request
├── navigate.rs       Code navigation: where-used / outline / hierarchy / versions / context packaging / source grep / pretty-print
├── adt.rs            ADT REST proxy /api/adt/**: passthrough to /sap/bc/adt/** with Basic auth + CSRF token/session handling (write methods retry once on 403)
├── dumps.rs          Structured ST22 analysis /api/dumps**: Atom feed parsing, (error type × program) grouping, /formatted text → header/termination point/call stack
├── checks.rs         ABAP Unit + ATC runners (create work item → fetch id → fetch results)
├── run.rs            Temporary ABAP execution POST /api/abap/run (throwaway classrun class: create → activate → run → delete)
├── cts.rs            CTS transport requests (create / read / release / delete)
├── export.rs         Package export (abapGit-style zip) + object meta verbs
├── import.rs         Package import (dependency-ordered creation + two-phase activation + dry_run preflight)
├── debug.rs          Remote debugging face /api/debug/** (breakpoints / stack / variable read-write / stepping)
├── debug_session.rs  Debug session carrier (own cookie jar + stateful headers; keeps the ICF context alive)
├── explore.rs        ADT quick search GET /api/objects/search + OpenSQL data preview POST /api/table/osql
│
│   ── Runtime core (shared by business & HTTP layers) ────────
├── runtime.rs        SharedState, run_blocking bridge (timeout/retry), audit ring, drain state, rate limiter, read-only/runtime-mode switches, Prometheus recorder
│
│   ── HTTP face layer ─────────────────────────────────────────
├── server.rs         axum Router assembly + middleware (auth / rate limit / runtime guard / multi-system scope rewrite / default-deny read-only tiers)
├── server_functions.rs  Handler domain for function & DDIC endpoints (/api/functions/**, /api/ddic/**, source reads, /api/dumps/**)
├── server_objects.rs    Handler domain for object write endpoints (/api/objects/**)
├── rfc_server.rs     Server mode: register with the Gateway + dispatch callbacks + webhook forwarding
│
│   ── Compile-time embedded assets (include_str!) ─────────────
├── index.html        Home-page HTML template, English ({{BASE_URL}} placeholder)
├── index.zh.html     Home-page HTML template, Chinese (selected by the client's Accept-Language: zh)
├── setup.html        Guided setup console, English
├── setup.zh.html     Guided setup console, Chinese
├── docs.html         Redoc documentation page (renders /openapi.json)
└── openapi-base.json OpenAPI 3.0.3 spec body (servers / version / auth scheme interpolated at runtime)
```

> Dependency direction (after the v0.25 restructure): `business domain layer → runtime.rs → FFI/connection layer`;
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
