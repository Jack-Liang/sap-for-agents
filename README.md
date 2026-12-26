# sap-for-agents

[English](./README.md) | [简体中文](./README.zh-CN.md)

An AI-native SAP gateway: a long-running HTTP service that lets AI agents — and any HTTP client — operate an SAP system end to end. Invoke any RFC/BAPI, read tables and ST22 dumps, navigate and **write ABAP code**, run tests, manage transports, export/import packages, even debug remotely — no SAP client, no SDK on the caller's machine.

- **Stack**: Rust (hand-written FFI over the SAP NWRFC SDK) + axum + tokio + serde
- **One endpoint for any BAPI**: `/api/rfc` describes the call in JSON — no per-BAPI glue code, no SDK install for callers
- **A development workbench, not just a caller**: ABAP/RAP/MSAG write orchestration (lock → write → activate in one request, behind an AI description gate that keeps objects documented), all-object navigation (where-used/outline/hierarchy/versions/context/grep), AUnit (+ coverage)/ATC (+ quickfix), CTS transports, package & single-object export/import, structured ST22 dump triage, remote debugging
- **Agent-shaped**: self-description + full endpoint catalog, MCP server (built-in tools + prompts + thin-plugin tools; live counts on the home page), cross-session API registry with a flat delivery port for external consumers, multi-system (one gateway ↔ N SAP systems), guided setup on first boot

The operator guide for AI lives in [`AGENTS.md`](./AGENTS.md).

> **Agent Skill**: [Jack-Liang/sap-for-agents-skills](https://github.com/Jack-Liang/sap-for-agents-skills) — packages this gateway as an Agent Skill for any supporting AI coding tool (Claude Code, Codex CLI, Cursor, …; skill docs: guided setup, full endpoint reference, ABAP object write orchestration). Install and go — no manual doc-feeding needed.

![Web UI of the gateway: the agents.md link to paste into your AI, a connectivity check, and the endpoint lists](docs/images/demo.jpg)

> ⚠️ **Risk disclaimer**: the HTTP API contract (`/api/**`) is **stable as of v1.0.0** (the first official release — breaking changes only land in minor versions, announced one version ahead). Beyond the contract, this remains an **experimental project** built primarily for learning, testing, and local development scenarios: it is not hardened for production use and offers no guarantee of stability or correctness. It grants RFC access with the full privileges of the configured `SAP_USER` — before using it, you must evaluate the risks yourself (data exposure, unauthorized calls, compliance, etc.) and take your own precautions. Use it against production SAP systems at your own risk; the authors accept no liability for any loss arising from its use.

## Documentation map

| File | Content |
|---|---|
| [`AGENTS.md`](./AGENTS.md) | **The operator guide for AI agents** — full endpoint walkthrough, pitfalls, workflows (bilingual: `AGENTS.zh-CN.md`) |
| [`docs/CONFIGURATION.md`](./docs/CONFIGURATION.md) | Full environment-variable reference + guided setup + multi-system `sap_systems.toml` |
| [`docs/EXAMPLES.md`](./docs/EXAMPLES.md) | `/api/rfc` request/response contract + worked call examples + BAPI quick reference |
| [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) | Module structure, concurrency model, upgrade path |
| [`docs/DEPLOYMENT.md`](./docs/DEPLOYMENT.md) | Deployment tips, Windows DLL notes, trust boundary |
| [`docs/RELEASING.md`](./docs/RELEASING.md) | Release checklist for maintainers |
| [`docs/SERVER_MODE.md`](./docs/SERVER_MODE.md) | Server mode deep-dive (SAP → HTTP callbacks) |
| [`docs/ISSUE-GUIDE.md`](./docs/ISSUE-GUIDE.md) | Anomaly-reporting guide for humans and AI agents (deterministic reproduction → self-healing checks → evidence blocks → mandatory redaction) |
| `/` · `/setup` · `/logs` · `/docs` on a running gateway | Unified web shell (no-refresh routing): home, configuration console, audit-log viewer, interactive Redoc; `/openapi.json` = machine-readable OpenAPI 3.0.3 spec |

## Table of Contents

- [Quick Start](#quick-start)
- [§1 Use Cases and Limitations](#1-use-cases-and-limitations)
- [§2 Configuration](#2-configuration)
- [§3 API](#3-api)
- [§4 Error Handling](#4-error-handling)
- [§5 Deployment](#5-deployment)
- [§6 Architecture](#6-architecture)
- [§7 Server Mode (Called by SAP)](#7-server-mode-called-by-sap)
- [§8 Releasing a New Version (Maintainers)](#8-releasing-a-new-version-maintainers)
- [License](#license)

---

## Quick Start

> **You need both of the following:**
> 1. **Prebuilt binary / Rust source**: provides the HTTP service and the SAP protocol binding code
> 2. **SAP NWRFC SDK**: SAP's proprietary C library that provides the actual SAP communication implementation (cannot be redistributed with this project due to licensing)

### Auto-install the SDK (recommended)

`start.sh` / `start.ps1` look for the SDK in this order:

1. **Environment variable `SAP_SDK_DIR`** — points to an already-installed SDK root (most flexible; common for Docker/CI)
2. **`nwrfcsdk/lib/<os>-<arch>/`** — the default path with library files already in place
3. **`nwrfcsdk/lib/<any>/nwrfcsdk-*.zip`** — auto-detected and extracted to the correct path ✨
4. None found → errors out with clear guidance

Easiest: drop the whole **matching-platform** zip you downloaded from SAP into any subdirectory under `nwrfcsdk/lib/` and run `./start.sh` — the script extracts it, locates the library files, copies them to `nwrfcsdk/lib/<os>-<arch>/` and cleans up. ⚠️ The zip must match your current platform (`.dylib`↔macOS, `.so`↔Linux, `.dll`↔Windows).

### Run from source

```bash
# 1. Install Rust (skip if already installed)
#    Windows: winget install Rustlang.Rustup
#    Linux/macOS: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# 2. Configure connection settings
cp .env.example .env        # then edit .env and fill in SAP connection params

# 3. One-shot environment check and launch (start.ps1 on Windows, start.sh on Linux/macOS)
./start.sh                  # or: powershell -File start.ps1

# 4. Verify (in a new terminal)
curl http://127.0.0.1:3000/health
# → {"status":"ok","version":"1.0.0"}
```

### Download a prebuilt binary (no Rust needed)

1. Open [GitHub Releases](../../releases) → pick the latest tag
2. Download the archive for your platform (`x86_64`/`aarch64` × `linux-gnu`/`apple-darwin`/`windows-msvc`); inside you'll find `sap_for_agents` (or `.exe`) + `README.md` + `.env.example` + the `nwrfcsdk/` directory skeleton
3. **Download the SAP NWRFC SDK**: register an account on the [SAP Support Portal](https://launchpad.support.sap.com) (requires SAP customer/partner status), search for `SAP NW RFC SDK`, download the zip for your platform, and place it into any subdirectory under `nwrfcsdk/lib/` (the startup script auto-extracts it)
4. `cp .env.example .env`, fill in the SAP connection parameters, run the binary

> **Windows**: CI builds a Windows x86_64 binary automatically (a `.def` file generates a stub import library to work around the MSVC linking restriction). After extracting the zip you still need to place `sapnwrfc.dll` yourself — see [`docs/DEPLOYMENT.md`](./docs/DEPLOYMENT.md).

### Option 2: Docker (deployment)

```bash
# 1. Copy and fill in the configuration
cp .env.example .env        # edit: fill in SAP connection params + SAP_SDK_HOST_PATH (below)

# 2. One-shot up (docker compose auto-builds + runs + mounts the SDK + injects config)
docker compose up -d --build

# 3. Verify
curl http://127.0.0.1:3000/health
```

Add one extra entry to `.env`: `SAP_SDK_HOST_PATH` — the **absolute path** of the Linux SDK directory on the host (e.g. `/opt/sap/nwrfcsdk`). compose mounts it into the container at `/app/nwrfcsdk`. This directory's layout must match `nwrfcsdk/` (containing `lib/linux-x86_64/libsapnwrfc.so`).

### First call

Once the service is up, any HTTP client can call it:

```bash
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{"func_name":"STFC_CONNECTION","inputs":{"REQUTEXT":"hello"},"string_outputs":{"ECHOTEXT":{"max_len":null}}}'
```

> Leave `max_len` as `null` — the service auto-discovers the field length from SAP metadata, so you don't have to fill it in by hand. More worked examples: [`docs/EXAMPLES.md`](./docs/EXAMPLES.md).

---

## 1. Use Cases and Limitations

**Good fit**

- Microservice architectures that let Python / Node / Java services call SAP over HTTP
- Automation scripts, ETL, reporting backends
- Local development and debugging of BAPIs

**Capability boundaries**

| Capability | Support |
|---|---|
| Connection | ✅ Direct connect (ASHOST), auto-reconnect, graceful shutdown |
| Scalar input | ✅ string/int/float auto-dispatched by JSON type; BCD/INT8/binary via explicit `{"type":"...","value":...}` |
| Scalar output | ✅ `int_outputs` (read as INT) / `string_outputs` (read as string, length auto-discoverable) / `auto_outputs` (read by the metadata's true type, preserving INT/FLOAT/INT8/binary semantics) |
| Table parameters (TABLES) | ✅ multi-row input + output traversal; fields with `"auto":true` are read by true type (INT/FLOAT/INT8/Base64), otherwise as string |
| Top-level structure parameters | ✅ `struct_inputs` / `struct_outputs` (e.g. BAPI_USER_CREATE.ADDRESS); output fields also support `auto` for true-type reading |
| BCD/INT8/binary input | ✅ `{"type":"BCD",...}` / `{"type":"INT8",...}` / `{"type":"BYTES",...}` (BYTES as Base64) |
| Metadata auto-discovery | ✅ field-length caching, no manual `max_len` needed (works for scalar/table/structure outputs) |
| API registry (agent memory) | ✅ every remote-enabled FM written through the gateway is auto-registered (`GET /api/registry`), so later sessions/agents reuse instead of re-explore; entries carry intent, pitfalls and example invocations and survive restarts (`SAP_REGISTRY_FILE`) |
| Delivery port (flat invoke) | ✅ `POST /api/invokes/{alias}` — registered APIs callable by external systems with flat JSON in/out (case-insensitive keys, true-typed outputs, row caps); the contract is derived from the **live server-side interface** (short 15s cache; gateway-side writes invalidate it immediately), so signature drift is picked up within that window at worst (invoking a function whose signature was changed outside the gateway returns a clear `409 SIGNATURE_STALE` instead of guessing); `GET /openapi.json` serves a typed service catalog of published entries for client codegen |
| Server mode (called back by SAP) | ✅ config-driven webhook forwarding (`SAP_ROLE=server`); see [§7](#7-server-mode-called-by-sap) |
| tRFC/qRFC/bgRFC | ⬜ Not supported |
| SSO/SNC secure logon | ⬜ Username/password only |

**Other limitations**

| Item | Notes |
|---|---|
| Concurrency | Multi-connection pool (default 8, configurable via `SAP_POOL_SIZE`); SAP calls from different requests run in parallel; when the pool is exhausted, `acquire` waits up to `min(120s, request timeout - 1s)` and then fails with `503 POOL_EXHAUSTED` (distinct from the 504 of a slow SAP call). Connections idle longer than `SAP_POOL_IDLE_VALIDATE_SECS` (default 30s) are `RFC_PING`-validated before reuse — zombie connections discarded by SAP-side restarts are caught at checkout instead of poisoning the first requests. Connection/create failures are retried by error code (up to 3 rounds with 300ms backoff; retries always use freshly created connections), making SAP warm-up windows (license check, half-ready CPIC) transparent to callers |
| Character set | Bridges SAP UC via UTF-16; UTF-8 input and output |
| Platforms | Windows/Linux/macOS × x86_64/aarch64 (`build.rs` auto-selects the SDK subdirectory) |
| RFC call timeout | Default 60s per call (`SAP_REQUEST_TIMEOUT_SECS`); `/api/rfc` accepts a per-request `timeout_secs` override; on timeout the call returns 504. The connection pool has its own acquire cap |

---

## 2. Configuration

The five connection variables are the minimum viable config (`.env`):

| Variable | Description |
|---|---|
| `SAP_ASHOST` | SAP application server hostname/IP |
| `SAP_SYSNR` | System number, e.g. `00` |
| `SAP_CLIENT` | Client number, e.g. `001` |
| `SAP_USER` | Logon account |
| `SAP_PASSWD` | Logon password |

> The five are **all-or-nothing**: none set and no `sap_systems.toml` → the gateway starts in **unconfigured mode** (business endpoints answer `503 SYSTEM_NOT_CONFIGURED`) and can be configured over HTTP through the [guided setup](./docs/CONFIGURATION.md#guided-setup-v017) API.

Beyond connection params, ~20 gateway variables tune the listen address, pool, timeouts, auth (`SAP_API_KEY`), read-only mode, runtime profile, rate limit, audit-noise exclusion (`SAP_AUDIT_EXCLUDE`), hot-settings/registry/OAuth-state files — the **full field reference** lives in [`docs/CONFIGURATION.md`](./docs/CONFIGURATION.md), together with the **guided setup flow** and the **multi-system** `sap_systems.toml` format (one process, N SAP systems; per-system `auth` blocks for basic / SSO2 / OAuth / plugin + SNC; SYSID-conflict quarantine). Runtime-configurable settings (no restart) are documented in [AGENTS.md](./AGENTS.md) → "Runtime gateway settings".

---

## 3. API

### Authentication (optional)

Once `SAP_API_KEY` is set, every `/api/*` business endpoint requires the request header `Authorization: Bearer <token>`; without it the service is unauthenticated (the localhost default). The probes `/health`, `/ready`, `/api/version`, and the public pages `/`, `/agents.md`, `/openapi.json` are always open.

> ⚠️ As soon as you expose the service to a network (`SAP_LISTEN_ADDR=0.0.0.0` or Docker deployment), **always** set `SAP_API_KEY`. Otherwise anyone who can reach the port can invoke any RFC with the privileges of `SAP_USER`. Failure returns `401 {"error":{"code":401,"key":"AUTH_INVALID","message":"..."}}` + `WWW-Authenticate: Bearer`.

### Probes

- `GET /health` — liveness, does not touch SAP: `{"status":"ok","version":"1.0.0"}`
- `GET /ready` — readiness, borrows a pool connection and calls `RFC_PING` (5s): `{"status":"ready","sap":"ok"}`, or 503 when SAP is unreachable (for K8s: `/health` = livenessProbe, `/ready` = readinessProbe)
- `GET /metrics` — Prometheus text format (pool gauges, RFC call counters/latency histogram; unauthenticated)
- `GET /api/version` — self-description: gateway version + git commit, capability switches (`mode`/`auth`/`read_only`/`adt`/`debug`/`registry`/`setup`/`rate_limit_rps`), latest-release check, lazily-cached SAP sysid/release. Public by design: an agent must learn `capabilities.auth` before holding a token

### Core endpoints

| Endpoint | Purpose |
|------|------|
| `POST /api/rfc` | Generic RFC/BAPI invocation (contract + examples: [`docs/EXAMPLES.md`](./docs/EXAMPLES.md)) |
| `POST /api/functions/search` · `GET /api/functions/{*name}` | Search functions by wildcard; inspect a function's full interface (+ `/doc`, `/source?prologue=true`, `/where-used`) |
| `POST /api/functions/{name}/invoke` | Typed invocation: function name from the path, body identical to `/api/rfc` minus `func_name` |
| `GET /api/objects/{type}/{name}/meta` · `source` · `where-used` · `outline` · `hierarchy` · `versions` · `context` | Object inspection & read-only navigation (before writing: exists / locked / active / author / description) |
| `POST /api/objects/{type}/{name}/create` · `replace` · `syntax` · `PUT …/source` · `DELETE …` | ABAP/RAP/MSAG code-edit orchestration: full lock→write→unlock→activate inside one request; **description gate** (v1.0.0): objects outside `$TMP` must carry a real description (name-copies rejected), DDL needs `@EndUserText.label`, public method declarations need ABAP Doc short text — else `400 CREATE_DESC_NAME_ONLY` / `DDL_LABEL_REQUIRED` / `METHOD_DOC_REQUIRED` |
| `POST /api/invokes/{alias}` | Delivery port: registered APIs callable with flat JSON (no SAP dialect); `GET /api/invokes/audit` for recent calls |
| `POST /api/abap/run` · `POST /api/tests/aunit` · `POST /api/atc/run` | Run an ABAP snippet; ABAP Unit (+ coverage); ATC checks |
| `GET`·`POST`·`PUT`·`DELETE /api/cts/requests…` | CTS transport requests (create / read / rename / release / delete) |
| `GET /api/export/package/{devclass}` · `POST /api/import/package/{devclass}` | Snapshot a package as an abapGit-style zip / install it back |
| `POST`·`GET`·`PUT`·`DELETE /api/debug/**` | Remote ABAP debugger (breakpoints / stack / variable read-write / stepping) |
| `GET /openapi.json` · `GET /docs` · `POST /mcp` | OpenAPI 3.0.3 spec (static paths + typed operations per published entry); Redoc UI; MCP server (stateless Streamable HTTP: tools + built-in prompts + thin-plugin tools) |

The **complete endpoint walkthrough** — every parameter, every pitfall, copyable examples — is [`AGENTS.md`](./AGENTS.md); the interactive typed reference is `/docs` (Redoc rendering of `/openapi.json`); the `/api/rfc` body contract with worked examples is [`docs/EXAMPLES.md`](./docs/EXAMPLES.md).

---

## 4. Error Handling

The server maps HTTP status codes by error source so callers can distinguish "caller errors" (4xx) from "upstream errors" (5xx):

| Status | Trigger | Source |
|---|---|---|
| `200 OK` | Call succeeded; search with no match (`count:0`) | `RFC_OK` (0) |
| `400 Bad Request` | Invalid request JSON; ABAP message/exception; invalid parameter/conversion failure; empty pattern; description-gate refusals (missing/lazy description, DDL label, method doc) | SAP 4/5/20/23; gateway `PATTERN_EMPTY` / `CREATE_DESC_NAME_ONLY` / `DDL_LABEL_REQUIRED` / `METHOD_DOC_REQUIRED` |
| `401 Unauthorized` | Missing / wrong token (when `SAP_API_KEY` is set) | gateway auth layer `AUTH_INVALID` |
| `403 Forbidden` | SAP authorization check failed; read-only mode write endpoints; runtime profile lockdown; setup switches | SAP 25; gateway `READ_ONLY` / `RUNTIME_MODE` / `SETUP_DISABLED` / `SETUP_LOCKED` |
| `404 Not Found` | Function / DDIC not found; route doesn't exist | SAP 17, or SAP 5 + key `FU_NOT_FOUND`/`NOT_FOUND`; gateway `ROUTE_NOT_FOUND` |
| `405 Method Not Allowed` | Method mismatch (e.g. POST to a GET endpoint) | gateway routing layer `METHOD_NOT_ALLOWED` |
| `409 Conflict` | Object locked by another editor/session (EU510); delivery-port signature drift; setup name exists; object not ADT-modifiable; concurrent debug session | gateway `OBJECT_LOCKED` / `SIGNATURE_STALE` / `SETUP_NAME_EXISTS` / `OBJECT_NOT_MODIFIABLE` / `DEBUG_SESSION_EXISTS` |
| `412 Precondition Failed` | etag conflict on lock-free DDIC writes (source changed since your read; re-read and retry) | gateway `ETAG_CONFLICT` |
| `422 Unprocessable Entity` | Request body missing a required field | axum deserialization `JSON_INVALID` |
| `429 Too Many Requests` | Rate limit exceeded (`SAP_RATE_LIMIT_RPS`) | gateway rate-limit layer `RATE_LIMITED` |
| `500 Internal Server Error` | ABAP runtime failure, out of memory, unknown | SAP 3/11 etc. |
| `502 Bad Gateway` | Communication failure, connection closed by peer | SAP 1/6 |
| `503 Service Unavailable` | SAP unreachable / not configured / SYSID-conflict quarantine; ADT disabled; pool exhausted; setup locked on open unauthenticated deployments | gateway `SYSTEM_UNREACHABLE` / `SYSTEM_NOT_CONFIGURED` / `SYSTEM_SYSID_CONFLICT` / `ADT_DISABLED` / `POOL_EXHAUSTED` / `SETUP_LOCKED` |
| `504 Gateway Timeout` | SAP-side timeout; gateway global / per-request timeout | SAP 9; gateway timeout |

All errors share the shape:

```json
{
  "error": {
    "code": 409,
    "key": "SIGNATURE_STALE",
    "message": "...",
    "hint": "SDK descriptor cache lags the latest signature; POST /api/admin/reload to refresh it (no process restart needed)"
  }
}
```

- `code` — **HTTP status code** (same as the response status line; not the SAP internal RC). Branch coarsely on `code`, finely on `key`
- `key` — machine code: an SAP error key (e.g. `FU_NOT_FOUND`) or a gateway key (`AUTH_INVALID` / `JSON_INVALID` / `RATE_LIMITED` / `METHOD_NOT_ALLOWED` / `ROUTE_NOT_FOUND` / `PATTERN_EMPTY`)
- `message` — human-readable description (may include the original SAP message text)
- `hint` — optional self-healing hint (v0.23.1): the actionable next step for known high-frequency errors — `SIGNATURE_STALE` → `POST /api/admin/reload`; `OBJECT_LOCKED` → the object may already sit in another transport (pass that number) or wait for the lock; `ADT_DISABLED` → configure the system's `adt.base_url`. Absent when no hint is known

> Special case: an empty search is not an error. `POST /api/functions/search` with no results returns `200 {"count":0,"functions":[]}`.

---

## 5. Deployment

Service-registration (systemd / NSSM / Windows Service), reverse-proxy + HTTPS guidance, Windows `sapnwrfc.dll` loading notes, connection-failure troubleshooting and the trust boundary: [`docs/DEPLOYMENT.md`](./docs/DEPLOYMENT.md). The one-line version: **this service does no authentication on its own — anyone who can reach the listen port can execute any RFC with the configured SAP account; always add `SAP_API_KEY` and/or a controlled network.**

---

## 6. Architecture

Module structure (lib/bin split + per-layer map), the concurrency model (`spawn_blocking` + connection pool + why `unsafe impl Send` is sound), and the implemented upgrade path: [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md). Short version: `business domain layer → runtime.rs → FFI/connection layer`, with the HTTP face only assembling routes and middleware; `/api/adt/**` bypasses the RFC pool entirely as a plain async HTTP passthrough.

---

## 7. Server Mode (Called by SAP)

Besides client mode (HTTP→SAP), this service also supports **server mode**: SAP calls back into this service over RFC and the call is forwarded to a configured HTTP webhook, implementing an "SAP → HTTP" reverse proxy. This is useful for letting ABAP call external microservices or for pushing business events out of SAP.

To enable: `SAP_ROLE=server`, together with a `servers.toml` configuring the gateway/program_id/functions/webhooks.

Full details (how it works, SM59 configuration, the webhook protocol, examples) are in **[`docs/SERVER_MODE.md`](./docs/SERVER_MODE.md)**.

---

## 8. Releasing a New Version (Maintainers)

The full checklist (local gates, CHANGELOG, version bump incl. `Cargo.lock`, tag & push, CI artifacts, notes) lives in [`docs/RELEASING.md`](./docs/RELEASING.md).

## Acknowledgments

Parts of this gateway absorb design and contracts from great open-source ABAP tooling — all permissively licensed, all implemented from scratch in Rust:

- [abapGit](https://github.com/larshp/abapGit) (MIT) — the package export/import model: file-naming + FULL folder logic, serialization conventions, dependency-ordered creation and two-phase activation (§10/§11 in AGENTS.md)
- [jfilak/sapcli](https://github.com/jfilak/sapcli) (Apache-2.0) — inspiration for the agent runtime surface: `abap run`, ABAP Unit, ATC, CTS, data preview and quick search endpoints (§12)
- [oisee/vibing-steampunk](https://github.com/oisee/vibing-steampunk) (MIT) — the remote debugger surface ports the ADT debugger contract it proved end-to-end, and the object-creation XML contract is cross-checked against it (§9/§14 in AGENTS.md; contract notes in `docs/DEBUGGER-CONTRACT.zh-CN.md`)
- [timkoehne/abap-adt-mcp](https://github.com/timkoehne/abap-adt-mcp) (MIT) — the v1.0.0 feature benchmark: the ATC quickfix / cloud-readiness / refactoring / completion / method-source / SAT traces / logpoints / named-token & policy surfaces were designed against its tool surface (every endpoint implemented from scratch in Rust)
- [abapify/adt-cli](https://github.com/abapify/adt-cli) (MIT) — inspiration for the code navigation, context packing, source version history, AUnit coverage, stateless batch activation, Pretty-Printer, CTS listing/rename, and RAP/MSAG object endpoints (§9/§12/§15 in AGENTS.md; every ADT endpoint verified live against SAP A4H 816 and implemented from scratch in Rust)

## License

This project is open-sourced under the [MIT License](LICENSE).

> **About the SAP NWRFC SDK**: this project links against SAP's proprietary SDK ([`build.rs`](./build.rs)); its use is governed by your agreement with SAP. The MIT license applies only to the source code in this repository and does not extend to the SDK itself.

> **Trademarks**: This is an independent, community-maintained project. It is not affiliated with, endorsed by, or sponsored by SAP SE. "SAP" and other SAP product names mentioned here are trademarks or registered trademarks of SAP SE, used solely to describe interoperability.
