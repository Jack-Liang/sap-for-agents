# AGENTS.md

[English](./AGENTS.md) | [简体中文](./AGENTS.zh-CN.md)

This file guides AI/Agents on how to use the sap-for-agents service.

## What it is

sap-for-agents is an **AI-native SAP gateway** (SAP NWRFC → REST): through it, you (the AI) can search, inspect, and invoke any RFC/BAPI function module — and go beyond invocation: write ABAP code (objects/RAP/MSAG with full lock → write → activate orchestration), run ABAP Unit/ATC checks, analyze ST22 dumps, manage CTS transports, export/import packages, read tables via OpenSQL, and debug remotely. All of it over HTTP, without installing an SAP client.

- **Project**: https://github.com/Jack-Liang/sap-for-agents
- **Issues**: https://github.com/Jack-Liang/sap-for-agents/issues

The service listens on `http://127.0.0.1:3000` by default (override with `SAP_LISTEN_ADDR`).

## Authentication (optional)

By default the service is **unauthenticated** (local access). If the deployer sets the `SAP_API_KEY` environment variable, all `/api/*` endpoints require the `Authorization: Bearer <token>` request header:

```bash
curl -H "Authorization: Bearer <SAP_API_KEY>" http://127.0.0.1:3000/api/functions/BAPI_USER_GETLIST
```

- Missing or wrong token → `401 {"code":401,"message":"..."}`.
- The probes `/health`, `/ready`, `/api/version` and the public pages `/`, `/agents.md`, `/openapi.json` are **always unauthenticated** (no token required).
- Whether auth is enabled is decided by the deployer. Check `GET /api/version` → `capabilities.auth` instead of probing by trial; the default local environment is usually unauthenticated.

## What you can do

| Goal | Endpoint |
|------|-----------|
| Gateway not configured yet (first run) → **guided setup**: checklist of what to ask the user for, then write & hot-load a system | `GET /api/setup` (public) → `POST /api/setup/system` |
| Runtime config management: **read / edit / remove one system, switch the default** (all hot, no restart, no file editing) | `GET`·`PUT`·`DELETE /api/setup/system/{name}`, `PUT /api/setup/default` |
| Want to change **gateway settings** at runtime (timeout / rate limit / read-only / API key / lang…) without a restart | `GET`·`PUT /api/settings` |
| New session → **list connected systems** (multi-system deployments; single-system ones list one entry — see "Multiple systems" below) | `GET /api/systems` (public) |
| You (or a human in SE37) **changed an RFC's parameters** and the gateway still reports the old signature → reload that system's runtime state (no restart) | `POST /api/admin/reload` (or `POST /api/s/{system}/admin/reload`) |
| You **changed `.env` or swapped the binary** and need the process to actually restart (drain, then exit; the supervisor brings it back) | `POST /api/admin/restart` (202; poll `/ready` until 503 → 200) |
| New session → **check the registry first**: cross-session memory of agent-built APIs (alias, intent, pitfalls, example invocations) | `GET /api/registry` |
| Want to publish/update one API's contract (intent / notes / example) | `PUT /api/registry/{alias}` |
| External system/frontend wants to call a registered API **without the SAP dialect** (flat JSON in / flat JSON out) | `POST /api/invokes/{alias}` |
| Want the typed service-catalog spec of all published registry APIs (for codegen) | `GET /openapi.json` (public; or `GET /api/openapi` with no params) |
| Want recent invoke history for troubleshooting (alias, function, duration, IP) | `GET /api/invokes/audit` |
| New session → **self-description first**: gateway version/commit, capability switches (auth / read_only / adt / registry / rate limit), SAP sysid & release | `GET /api/version` (public) |
| Don't know which functions exist → fuzzy search by name | `POST /api/functions/search` |
| Know the function name, want to know how to fill parameters (always fresh — server-side read) | `GET /api/functions/{name}` |
| Want full function documentation (purpose, examples) | `GET /api/functions/{name}/doc` |
| Want the fields of a table/structure | `GET /api/ddic/type/{name}` |
| Want to understand a field's meaning and valid values | `GET /api/ddic/field/{table}/{field}` |
| Want the function's ABAP source (how it's implemented) | `GET /api/functions/{name}/source` |
| Want function source + signatures of the functions it calls (one round trip) | `GET /api/functions/{name}/source?prologue=true` |
| Want the source of a program/report/include | `GET /api/programs/{name}/source` |
| Want to read transparent table data (without calling RFC_READ_TABLE directly) | `POST /api/table/read` |
| Want to list ABAP short dumps (structured: error type, program, user, time) | `GET /api/dumps` |
| Want to know **what keeps failing** (dumps grouped by error type + program) | `GET /api/dumps/grouped` |
| Want one dump's call stack / failing line / component (without the 45KB–1MB ST22 text) | `GET /api/dumps/{key}/detail` |
| Want the raw full ST22 text (What happened/Error analysis) | `GET /api/adt/runtime/dump/{key}/formatted` |
| Want to **create** an ABAP object (prog / incl / class / intf / func / fugr / cds / dcl / bdef / srvd / srvb / msag / tabl / stru / package), optionally with first source | `POST /api/objects/{type}/{name}/create` |
| Want to **publish / unpublish** a RAP Service Binding (OData V2/V4) | `POST`·`DELETE /api/objects/srvb/{name}/publish` |
| Want to **read / write** structured Message Class entries (`MSAG`) | `GET`·`PUT /api/objects/msag/{name}/messages` |
| Want to **modify** ABAP code (any source-bearing type above) | `PUT /api/objects/{type}/{name}/source` |
| Want AI-style editing (unique find-and-replace, verified) | `POST /api/objects/{type}/{name}/replace` |
| Want to syntax-check source **without** writing it | `POST /api/objects/{type}/{name}/syntax` |
| Want to **read** an object's source with original casing (incl / intf / cds / fugr included) | `GET /api/objects/{type}/{name}/source` |
| Want to **delete** an object (a fugr takes its function modules with it) | `DELETE /api/objects/{type}/{name}?group=&transport=` |
| Want to **snapshot a package** as an abapGit-style file tree (git-friendly zip; backup / SAP↔local diff) | `GET /api/export/package/{devclass}` |
| Want to **snapshot ONE object** as an abapGit file set (byte-perfect via installed abapGit, or gateway-native; edit-then-import) | `GET /api/export/object/{type}/{name}` |
| Want exists / locked / active / author of an object **before writing** (one round trip) | `GET /api/objects/{type}/{name}/meta` |
| Want to **install an exported zip back** into a package (round-trip; dependency-ordered, two-phase activation) | `POST /api/import/package/{devclass}` |
| Want to **install ONE object's file set** back (export↔import symmetric; read-back verified) | `POST /api/import/object/{devclass}` |
| Want to read/write ABAP class sources and other ADT (Eclipse tooling) resources | `ANY /api/adt/{path}` |
| **Actually invoke an SAP function** | `POST /api/rfc` |
| Want to invoke a function **without** filling `func_name` (typed endpoint) | `POST /api/functions/{name}/invoke` |
| Want a machine-readable OpenAPI spec of this gateway | `GET /openapi.json` (public) |
| Want a spec with **typed operations per BAPI** (params/types/fields expanded) | `GET /api/openapi?functions=BAPI_X,BAPI_Y` |
| Want to know **who calls a function** before editing it (where-used; CROSS usage-index channel, falls back to the RFC environment engine — response `channel` says which) | `GET /api/functions/{name}/where-used` |
| You are an MCP client (Claude etc.) — mount the gateway as an MCP tool server | `POST /mcp` (Streamable HTTP, stateless; protocol 2025-03-26/2025-06-18, structured tool output on the latter) |
| Want to know **who uses ANY object** (class / intf / prog / table / stru / CDS / func) | `GET /api/objects/{type}/{name}/where-used` |
| Want an object's **structural outline** (methods / types / line ranges, without full source) | `GET /api/objects/{type}/{name}/outline` |
| Want a class/interface **inheritance hierarchy** (supertypes & subtypes) | `GET /api/objects/{type}/{name}/hierarchy` |
| Want **historical source versions** of an object (list or fetch one version) | `GET /api/objects/{type}/{name}/versions[/{id}]` |
| Want target source + **stripped Public API** of its dependencies in one call | `GET /api/objects/{type}/{name}/context` |
| **Grep ABAP source** across a package or explicit object list (pure ADT) | `POST /api/objects/grep` |
| **Batch-activate** cross-dependent objects written with `activate:false` | `POST /api/objects/activate` |
| Format ABAP source code via SAP Pretty-Printer (read-only safe) | `POST /api/abap/format` |
| Run an ABAP snippet (temp classrun class, auto-delete) | `POST /api/abap/run` |
| Run ABAP Unit tests (json / junit4 / raw; optional `coverage:true` + `include_statements:true`) | `POST /api/tests/aunit` |
| Run ATC code checks (findings as JSON) | `POST /api/atc/run` |
| List / create / read / rename / release / delete CTS transport requests | `GET`·`POST`·`PUT`·`DELETE` `/api/cts/requests…` |
| Search ALL object types by name (ADT quick search) | `GET /api/objects/search?q=` |
| OpenSQL SELECT via ADT data preview (pooled tables, joins) | `POST /api/table/osql` |
| Debug ABAP remotely (breakpoints / listen / stack / **variable write** / step-resume; observe-only on read-only systems) | `POST`·`GET`·`DELETE /api/debug/**` |
| Per-system login: SSO2 / SNC / ADT mTLS+OAuth2 / auth plugin | `auth.*` / `adt.*` blocks in `sap_systems.toml` (see §13) |
| **Browser-authorize** a BTP trial oauth system (authorization_code → refresh token, v0.23) | `POST /api/setup/system/{name}/authorize` |
| **abapGit repo lifecycle** (register/list/status/pull/push/deregister; git ⇄ SAP sync via the persistent bridge) | `GET`·`POST`·`DELETE /api/repos**` (see §16) |
| **Plugin ecosystem**: install a thin plugin (zip/URL), call its ops through its own SAP-side bridge FM, read its doc | `POST /api/plugins/install`
| **Quickfix** a finding (proposals → apply — local splice + write pipeline; capability-gated; read-only blocks apply, allows proposals) | `POST /api/quickfixes/proposals` · `POST /api/quickfixes/apply` |
| **ATC exemption** (proposal form → submit; approver/reason/justification; unfixable findings leave an audit trail) | `GET`·`POST /api/atc/findings/{marker}/exemption` |
| **Transport review diff** (every diffable object vs its pre-transport version; LIMU mapped; skipped with reasons) | `GET /api/cts/requests/{n}/diff` |
| **Version diff** (from/to selectors: id / transport substring / index) | `GET /api/objects/{type}/{name}/diff?from=&to=` |
| **Delete pre-check** (Eclipse delete-dialog call — read-only; locking transport + messages) | `POST /api/objects/delete-check` |
| **Method-level source** (METHOD…ENDMETHOD slice; AMDP-aware; body-only auto-wrap; in_class for testclasses) | `GET`·`PUT /api/objects/class/{name}/methods/{method}` · `GET .../includes` |
| **Method description** (ABAP Doc shorttext upsert above the declaration — main-source include only) | `description` field on `PUT /api/objects/class/{name}/methods/{method}` |
| **Refactoring** (rename / extract_method / change_package × evaluate|preview|execute — backend applies on execute) | `POST /api/refactoring` |
| **Code completion** (proposal | insertion | elementinfo) | `POST /api/abap/complete` |
| **Debugger watchpoints** (session-scoped; qs params; condition change returns new id) | `POST`·`PUT`·`DELETE /api/debug/sessions/{sid}/watchpoints` |
| **Dynamic logpoints** (dlp — capability-gated; read-only blocked) | `POST`·`GET`·`DELETE /api/debug/logpoints(/{id}/logs)` |
| **Clean Core check** (SAP cloudification repo 24h-cache + backend apireleases; prohibited outranks) | `POST /api/cloud/check` |
| **Per-system policy** (allowed_packages / denied·allowed_tables / allowed_transports / allow_free_sql — enforced in the shared layer, MCP included) | `[systems.x.policy]` in `sap_systems.toml` |
| **Named tokens + roles** (admin|write|read, per-token system allowlist, expiry — fully backward compatible with `SAP_API_KEY`) | `sap_users.toml` (`[[tokens]]`) · `GET`·`POST`·`DELETE /api/users` |
| **Audit log file + viewer** (JSONL per API call with caller identity; MCP args redacted; observer noise excludable via `SAP_AUDIT_EXCLUDE` path prefixes) | `SAP_AUDIT_FILE` · `SAP_AUDIT_EXCLUDE` · `GET /api/audit` · `GET /logs` (browser page) |
| **ADT capability probe** (discovery → named capability map; missing collections answer 503 ADT_CAPABILITY_MISSING instead of raw 404) | `GET /api/caps` · `adt_capabilities` on `/api/systems` |
| **SAT runtime traces** (parameters → config → hitlist/dbAccesses/statements aggcalltree; matrix guard; placeholder-user guard) | `GET/POST/DELETE /api/traces**` |
| **RAP generator** (feed → schema/content → validate → preview → generate (+ batch activate); chained `run` with dry_run) | `GET/POST /api/rap/**` · `POST /api/rap/run` |
| **Service binding details / V2 publish** (binding doc + V4 serviceGroup; publish/unpublish by name+version) | `GET /api/objects/srvb/{name}/details` · `POST /api/services/odatav2/{publish,unpublish}` |
| **abapGit zero-bridge ADT face** (external-info pre-check / pull simulation check / stage listing / branch switch — no `$SFA_BRIDGE` needed) | `POST /api/repos/external-info` · `POST /api/repos/{pkg}/check` · `GET /api/repos/{pkg}/stage` · `POST /api/repos/{pkg}/branch` |
| **Small endpoints bundle** (validate-before-create / inactive list / main-programs / test-include / textelements / CTS add-remove objects / cross-system source diff) | `POST /api/objects/validate` · `GET /api/objects/inactive` · `GET .../main-programs` · `POST .../test-include` · `GET/PUT .../textelements/{cat}` · `POST /api/cts/requests/{n}/objects` · `GET /api/compare/source` |

### §17. v1.0.0 feature notes

**Capability probe (P0).** `GET /api/caps` resolves the ADT discovery document into a named
capability map (quickfixes / refactorings / traces / dlp / apireleases / abapgit / …), cached
per system (10 min TTL). Every new feature endpoint passes `require_cap` first: on systems
where the collection is absent (e.g. 7.52 without the service), the answer is
**503 `ADT_CAPABILITY_MISSING`** naming the missing collection — an expected degradation,
not a raw 404. `/api/systems` cards carry `adt_capabilities` + `platform` (cloud|onprem).

**Quickfix & exemptions (P1).** Quickfix apply is client-side composition (the same as every
implementation of it): fetch deltas → splice bottom-up (1-based lines / 0-based columns) →
rewrite through the lock→write→activate pipeline. Deltas targeting other objects are skipped
with `edits_skipped`. Exemptions: the server merges the proposal automatically — pass only
approver/reason/justification; if the ATC customizing has no approver configured you get
503 `ATC_EXEMPTION_NOT_CONFIGURED`. Non-ASCII justification is numeric-entity escaped
(ASCII-safe bodies).

**Diffs (P1).** `transport_diff` and `object_diff` are read-only views backed by the
`relations/versions` feed: the baseline is the last revision tagged with the transport
number (title or link), falling back to newest-previous. Patches are unified diffs via
`similar`; context adjustable.

**Traces (P6).** Creating a trace request *arms* the measurement (no start/stop): the
`processType→objectType` matrix is enforced client-side, placeholder users
(SSO/SSO2/OAUTH/BROWSER) are rejected, `parameters_id` comes from the parameters POST
(Location header). Read-only systems can read lists and analyses but not configure.

**Named tokens (P7).** Priority: `SAP_API_KEY` (anonymous admin — unchanged) → token table →
no-auth+loopback (anonymous admin) → 401. Roles: admin (everything incl. config plane),
write (object plane + execution + debug + repos), read (GET/HEAD + /mcp; content-level
policy still applies). Token `systems` allowlist is enforced in the `Sap` extractor
(403 `TOKEN_SYSTEM_FORBIDDEN`). Audit lines carry `caller` + `role`.

**abapGit zero-bridge face (P5/P10).** The four new operations ride abapGit's own ADT
service (`/sap/bc/adt/abapgit/**`) — no bridge package, no bridge versioning. The core six
endpoints (register/status/pull/push/deregister) stay on the bridge; full dual-engine
unification is a follow-up. `auth.password` accepts `${VAR}` interpolation everywhere
(secrets never enter the conversation).

**RAP generator (P9).** Generator feed → schema/content → validate → preview → generate
(backend-side, `corrNr` transport) → batch activation. `POST /api/rap/run` chains all of it
with `dry_run` stopping at preview. Capability-gated (`rap_generator` collection).

**Stability.** From v1.0.0 `/api/**` is a stable contract: breaking changes only in minor
versions, announced one version ahead. · `POST /api/plugins/{name}/call` · `GET /api/plugins/{name}/doc` (see §16) |
| Human-friendly interactive API docs | `GET /docs` (Redoc rendering of the spec) |

## First-run setup (agent-guided configuration)

A fresh deployment (no `sap_systems.toml`, no `SAP_*` connection env vars) **still starts and listens** — every SAP-touching endpoint answers `503 SYSTEM_NOT_CONFIGURED` until a system is configured. That state is your cue to onboard the user:

```bash
# 1. Discover: what's missing, which fields to ask for, whether writes are allowed
curl http://127.0.0.1:3000/api/setup
# → {"configured":false,"writable":true,"fields":[{"name":"ashost","required":"direct form",...},...],
#    "example":{...},"connection_forms":{...}}

# 2. Interview the user per the fields list: a short system name (lowercase, e.g. a4h),
#    ashost/sysnr/client, user, password. Recommend a ${VAR} password so the secret
#    never appears in plaintext (it is interpolated from the environment at connect time).

# 3. Submit: validated → real test connection → persisted → hot-loaded (no restart)
curl -X POST http://127.0.0.1:3000/api/setup/system -H "Content-Type: application/json" \
  -d '{"name":"a4h","ashost":"vhcala4h","sysnr":"00","client":"001",
       "user":"DEVELOPER","passwd":"${SAP_A4H_PASSWD}"}'
# → {"saved":true,"default":true,"file":"sap_systems.toml",
#    "connection":{"tested":true,"sysid":"A4H","release":"753",...},"systems_count":1,...}

# 4. Confirm — the gateway is fully operational immediately
curl http://127.0.0.1:3000/api/systems
```

- Body fields mirror one `[systems.{name}]` table of `sap_systems.toml` (unknown keys → 422); load-balanced connections use `conn: {"MSHOST": "...", "R3NAME": "...", "GROUP": "..."}` instead of `ashost`/`sysnr`.
- Human handoff: an unconfigured desktop run auto-opens `/setup` in the user's browser; the page offers a copy-paste message describing exactly this flow (address filled in). If the user pastes it to you, just execute the steps above. The same page is the full **configuration console** once configured (add/edit/remove/switch systems in the browser).
- The connection is **tested before anything is persisted** — wrong host/credentials return `502 SETUP_CONNECT_FAILED` (or `502 SETUP_CONNECT_TIMEOUT`) and nothing is written. `test:false` skips the check for offline pre-provisioning.
- Success = persisted to `sap_systems.toml` **and hot-loaded**. The first system always becomes the default; add more systems later the same way (`default:true` switches the default). If the process had been running on env-var config, that system is persisted into the file too, so a restart changes nothing.
- `409 SETUP_NAME_EXISTS` → pick another name; `409 SYSTEM_SYSID_CONFLICT` → two backends share a SYSID (see "Multiple systems"); `403 SETUP_DISABLED` → the deployer set `SAP_SETUP=off`; `403 SETUP_LOCKED` → writes are blocked on **non-loopback, unauthenticated** deployments (anti-abuse: no credential-relay / internal probing / DNS-rebinding config writes) — the fix is a deploy-side switch: `SAP_API_KEY` for authenticated remote access or `SAP_SETUP=force` to override deliberately.

### Runtime system management (v0.20: no restart, no file editing)

All four management verbs share the same write gate (above) and the same test-before-persist discipline:

```bash
# Read one system's config (passwd NEVER echoed — ref form or "set" flag only)
curl http://127.0.0.1:3000/api/setup/system/a4h
# → {"name":"a4h","default":true,"ashost":"vhcala4h","sysnr":"00",...,"passwd":{"ref":"${SAP_A4H_PASSWD}"},"source":"toml"}

# Edit (partial update: omitted fields keep their stored values — change just the password)
curl -X PUT http://127.0.0.1:3000/api/setup/system/a4h -H "Content-Type: application/json" -d '{"passwd":"${SAP_A4H_PASSWD2}"}'
# → validated → test connection (skip with "test":false) → toml entry replaced in place → hot-swapped (old pool drains via in-flight requests)

# Remove (hot-unload; the default flag auto-promotes the first remaining system)
curl -X DELETE http://127.0.0.1:3000/api/setup/system/a4h
# Deleting the LAST system requires ?force=true (explicit consent back to unconfigured mode: 503 SYSTEM_NOT_CONFIGURED)

# Switch the default system (unprefixed paths hit it afterwards) — hot
curl -X PUT http://127.0.0.1:3000/api/setup/default -H "Content-Type: application/json" -d '{"name":"a4h"}'
```

- **Renaming a system is not supported** (the name is the URL segment, the toml key, and the audit/registry reference) — delete and re-add instead.
- Every write also updates `sap_systems.toml` in place, so a restart changes nothing (single source of truth).

### Runtime gateway settings (v0.20: hot, persisted to `sap_gateway.toml`)

Three tiers, honestly labeled by `GET /api/settings` (each item carries a `source`: `default` / `env` / `file`):

- **hot** — applied on the next request and persisted: `request_timeout_secs`, `rate_limit_rps` (0 = off), `read_only` (global; OR-ed with per-system flags), `api_key` (value never echoed; `""` disables auth), `drain_secs`, `update_check`, `lang`.
- **apply_on_system_rebuild** — global defaults baked into system handles (`pool_size`, `pool_idle_validate_secs`, `adt_base_url`): change affects systems created/edited afterwards; change a *running* system via `PUT /api/setup/system/{name}`.
- **apply_on_restart** — `listen_addr`, `mode`, `systems_file`, `registry_file`: edit `.env` and restart (the `/setup` console has a restart button).

```bash
curl http://127.0.0.1:3000/api/settings
# → {"hot":{"request_timeout_secs":{"value":60,"source":"default"},...},
#    "apply_on_system_rebuild":{...},"apply_on_restart":{...},"file":"sap_gateway.toml"}

curl -X PUT http://127.0.0.1:3000/api/settings -H "Content-Type: application/json" \
  -d '{"request_timeout_secs":120,"rate_limit_rps":10,"read_only":true}'
# → {"saved":true,"applied":["request_timeout_secs","rate_limit_rps","read_only"],...}
#    effective immediately (next request uses the new values) and persisted.
```

- Writes share the same gate as system config (unauthenticated → loopback only).
- Persistence is a separate file `sap_gateway.toml` (`SAP_GATEWAY_FILE`, 0600 — holds the API key in plaintext, same trust level as `.env`); precedence **file > env > default**; delete a key from the file to fall back to env.
- Changing the API key takes effect immediately — the *next* request (including yours) needs the new Bearer token. Don't lock yourself out.

## Standard workflow

Most tasks follow six steps: **check registry → search → inspect interface → read docs → view source → invoke**:

```
0. Check registry   GET  /api/registry              Reuse what earlier sessions built (skip when empty)
1. Search functions POST /api/functions/search      Find the target function name
2. Inspect interface GET /api/functions/{name}      See parameter names, types, directions
3. Read docs         GET /api/functions/{name}/doc  Understand purpose, constraints, examples
4. View source       GET /api/functions/{name}/source  Understand the implementation (optional)
5. Invoke            POST /api/rfc                   Fill parameters per the interface and execute
```

> Do not skip step 2 and invoke directly — SAP parameter names are case-sensitive and must be uppercase, and the type (CHAR/INT/BCD...) determines how to pass values. Inspecting the interface first avoids 90% of parameter mistakes.

## Multiple systems

The gateway can be deployed with **several SAP systems connected at once** (configured by the deployer via `sap_systems.toml`). All `/api/*` business endpoints work unchanged (they hit the **default** system), and every one of them also has a **scoped form** that targets a specific system — insert `/api/s/{system}` where the `/api` prefix sits:

```bash
curl http://127.0.0.1:3000/api/s/prd/rfc                  # POST → invoke on system "prd"
curl http://127.0.0.1:3000/api/s/prd/functions/BAPI_USER_GETLIST
curl http://127.0.0.1:3000/api/s/a4h/dumps/grouped
curl http://127.0.0.1:3000/api/s/prd/ready                # that system's readiness
```

- Start a session with `GET /api/systems` — it lists each system (`name`, whether `default`, `read_only`, `adt`, `sysid`, `quarantined`, `needs_reauth` — OAuth refresh token rejected, probe silenced until re-authorization — plus connection status `connected` / `connect_error` from the 60s probe). On a single-system deployment it returns one entry and you can ignore scoping entirely.
- **The gateway always starts, even when SAP is unreachable** (v0.19: every system connects lazily — no startup fail-fast). Connection problems surface as degraded status instead of a dead process: `GET /api/systems` shows `connected:false` + `connect_error`, `/ready` returns 503 (strict, for load balancers), the home page shows an amber banner with the failing systems' errors, and business calls to an unreachable system return **503 `SYSTEM_UNREACHABLE`** with the original RFC detail. Recovery is automatic: the 60s probe flips status back, business calls retry on demand. **Probe backoff**: a system failing 4+ probes in a row is re-probed exponentially less often (×2 per extra failure, capped at ×10 — one probe per ~10 min), so a long-dead system no longer spams the RFC error trace every minute; business calls are unaffected (they connect on demand). **Auth breaker**: a system whose *connect* is rejected with `RFC_LOGON_FAILURE` (password changed/expired, user locked — each attempt is a counted failed logon at SAP) for 2 consecutive probe rounds opens an auth breaker: probing drops to a canary (1 per ~10 min) and auto-clears on the first successful connect, so the gateway never hammers SAP with repeated failed logons (account-lock protection; the SAP warm-up license window self-heals within one canary period). Business calls are unaffected; `/api/systems` cards carry `auth_failed`, and `POST /api/admin/reload` or `PUT /api/setup/system/{name}` clears the breaker immediately. `POST /api/admin/reload` probes the system immediately and resets the backoff — the manual "I fixed it, confirm now" channel. Only real config-shape errors (toml syntax, missing default) still abort startup.
- Unknown system name → `404 SYSTEM_UNKNOWN` (the error lists valid names). Compare objects across systems by calling the same read endpoint under two scopes (e.g. `/api/functions/ZFOO/source` on `a4h` vs `prd`) and diffing.
- Flat delivery port `/api/invokes/{alias}` is **routed by the entry's recorded `system`** (aliases are global); an explicit scope that disagrees with the entry returns `409 SYSTEM_MISMATCH`. `GET /api/registry?system=prd` filters entries.
- MCP tools accept an optional `system` argument (default = default system).
- Systems can also be **managed at runtime**: `POST /api/setup/system` adds, `PUT/DELETE /api/setup/system/{name}` edits/removes, `PUT /api/setup/default` switches the default — all validate, persist to `sap_systems.toml` and hot-apply (see "First-run setup"). No restart needed for any of them.
- An SAP-side **RFC interface change** (parameters added/removed/retyped in SE37) is cached in three places — the SAP-side function-group load **per connection**, the SDK's function/type descriptor cache **per SYSID, process-global** (sapnwrfc.h: "The RFC Runtime maintains a cache for every R/3 System ID" — swapping connections does NOT refresh it), and the gateway's metadata cache **per function name**. `POST /api/admin/reload` drops all three: it bumps the connection-pool generation (idle connections closed at once, borrowed ones dropped when returned), clears the function/DDIC metadata cache, and removes the matching SDK cache entries by name (`RfcRemoveFunctionDesc`). Optional body `{"func_names":["Z_FOO"]}` point-removes functions that were invoked but never introspected. This is the "restart" an agent or a frontend should call; it does **not** restart the process and does **not** re-read `.env` / `sap_systems.toml`. Scoped form `POST /api/s/{system}/admin/reload`. Response: `system`, `connections_closed`, `func_metadata_cleared`, `type_metadata_cleared`, `sdk_desc_removed`, `sdk_type_removed`.
- When the change lives **outside** a system's runtime state (`.env` values, a new binary), you need `POST /api/admin/restart`. It returns **202 immediately** and restarts asynchronously: `/ready` starts answering **503 + `Retry-After`** for `SAP_DRAIN_SECS` seconds (default 5) while the listener keeps finishing in-flight requests, then the process exits `0`. **It only comes back if a supervisor restarts it** (`start.sh` guard loop, launchd `KeepAlive`, systemd `Restart=always`, docker `--restart`); started as a bare `exec`, it stays down. Correct client sequence: POST → get 202 → poll `/ready` → see 503 (do not retry work yet) → see 200 → resume. `SIGTERM`/`SIGINT` follow the same drain path, so a plain `kill` no longer produces `ECONNREFUSED` — callers get a retryable 503 instead.
- `/api/admin/reload` and `/api/admin/restart` sit behind the **same gate as config writes** (v0.20): unauthenticated deployments can only call them from the loopback host (Host header must be loopback too — anti DNS-rebinding); remote callers set `SAP_API_KEY` and pass the Bearer token. The gateway's own `/setup` console ships a restart button.
- Several entries pointing at the **same system with different clients** (same ashost/sysnr, different `client`) are fully supported: repository objects are cross-client in SAP, so signatures are identical and each entry still gets its own pool / ADT / registry namespace.
- Hard limit: two **different backends** sharing one SYSID (e.g. cloned dev containers reached via different hosts) are quarantined with `503 SYSTEM_SYSID_CONFLICT` — the SDK's descriptor cache is partitioned by SYSID, so cross-backend SYSID twins would silently share wrong signatures.

## Endpoint quick reference (copyable examples)

### 0. Registry — cross-session memory **and** delivery port

The registry is the gateway's persistent memory: every remote-enabled function module successfully written **through this gateway** is auto-registered as a `draft` entry (idempotent; your intent/notes are never clobbered), and deleting the FM tombstones its entry. Storage is a local JSON file (`SAP_REGISTRY_FILE`, default `./registry.json`) — it survives gateway restarts and does not depend on SAP.

```bash
# What did previous sessions build? (step 0 of every session)
curl http://127.0.0.1:3000/api/registry
# → {"count":1,"version":1,"entries":[{"alias":"z_calc","func_name":"Z_CALC",
#     "intent":"...","notes":"...","example":{...},"status":"draft",...}]}

# Filter by substring (alias / func_name / intent, case-insensitive)
curl 'http://127.0.0.1:3000/api/registry?q=customer'

# Enrich an auto-registered draft (PUT = FULL replace: GET first, merge, PUT back)
curl -X PUT http://127.0.0.1:3000/api/registry/z_calc \
  -H "Content-Type: application/json" \
  -d '{"func_name":"Z_CALC","group":"ZMATH","intent":"customer list for the frontend",
       "notes":"must pass MAX_ROWS; read-only, no commit needed",
       "example":{"inputs":{"IV_A":20,"IV_B":22}},"status":"published"}'

# One entry · delete (tombstone by default — the record stays for archaeology)
curl http://127.0.0.1:3000/api/registry/z_calc
curl -X DELETE 'http://127.0.0.1:3000/api/registry/z_calc'            # → status "deleted"
curl -X DELETE 'http://127.0.0.1:3000/api/registry/z_calc?purge=true' # physical removal
```

- Entry fields: `alias` (unique lowercase URL-safe id, `team/name` prefixes allowed), `func_name`, `group`, `intent` (what it's for), `notes` (pitfalls/know-how), `doc` (consumer-facing Markdown documentation, shown in the OpenAPI catalog), `example` (sample invoke body), `status` (`draft`/`published`; tombstones show `deleted`, hidden from the default list — `?include_deleted=true` reveals them), `max_rows` (row cap for flat invokes; default 100).
- Deleting the SAP object **tombstones** the entry (never silently removes); writing the same function again revives it. Fugr deletes do not cascade to member FM entries — clean those up manually when you delete whole groups.
- Re-registering a function keeps your `intent`/`notes`/`example` — only status/group/timestamps are refreshed. Registration failure never fails the SAP write itself (it degrades to a warning in the write response).
- MCP clients: the `list_registry_apis` tool is the same catalog.

#### Delivery port: `POST /api/invokes/{alias}` (flat JSON in / flat JSON out)

Published (or draft) entries are callable by **external systems without any SAP dialect** — no uppercase-parameter conventions, no output-read declarations. The contract is derived from the function's **live server-side interface** (`FUNCTION_IMPORT_INTERFACE`), cached with a short 15s TTL to absorb call bursts — drift from any source is picked up within that window at worst: signature changes made **through this gateway** invalidate the cached contract immediately (write hook), and direct SE37 edits surface on the next call after the TTL lapses (plus the `409 SIGNATURE_STALE` execution-side guard below). The execution side marshals via the SDK's SYSID-keyed descriptor cache: signature changes made **through this gateway** drop the stale cache entry automatically (write hook), so the new signature is callable immediately; only changes made **outside** the gateway (direct SE37 edits) leave the SDK stale, and touching such a parameter returns `409 SIGNATURE_STALE` telling you to call `POST /api/admin/reload` — no process restart involved (see the write section):

```bash
# Frontend/other-language consumer calls a registered API — this is the whole API:
curl -X POST http://127.0.0.1:3000/api/invokes/z_calc \
  -H "Content-Type: application/json" \
  -d {"iv_a": 20, "iv_b": 22}
# → {"EV_SUM": 42}          ← flat response, true types (INT→integer, BYTE→Base64)

# Row cap for output tables: ?limit= > entry max_rows > default 100
curl -X POST 'http://127.0.0.1:3000/api/invokes/bapi-users?limit=50' -d {} -H "Content-Type: application/json"
```

- Body keys are **case-insensitive** (`requtext` = `REQUTEXT`); unknown keys → `400 INVOKE_PARAM_UNKNOWN` (with the allowed list — catches typos instead of swallowing them). Structures are JSON objects, tables are arrays of row objects.
- All outputs come back by true type; output tables are row-capped (`?limit=`, entry `max_rows`, default 100) — a `"_truncated": [...]` key appears when a table was cut.
- `GET /openapi.json` (public) carries a **typed operation per published entry** (intent/notes/example flow in) — hand that URL to openapi-generator and consumers get a client SDK. `GET /api/openapi` with no params returns the same catalog, freshly built. The public spec is watcher-preheated and cached, so it stays fast and available even when SAP is down.
- Tombstoned entries → 404 (their FM was deleted). Draft entries are invocable but stay out of the public catalog until `status:"published"`.
- `GET /api/invokes/audit` — the last ~500 calls (alias, function, ok/status, duration, caller IP; newest first). Quick troubleshooting without log access.

### 1. Search functions

```bash
curl -X POST http://127.0.0.1:3000/api/functions/search \
  -H "Content-Type: application/json" \
  -d '{"pattern":"BAPI_USER_*","max_results":10}'
```

- `pattern`: function name wildcard; `*` matches anything. E.g. `BAPI_*`, `RFC_*`.
- Returns a `functions` array; each item has `name` / `group` / `description`.
- No match returns `200 {"count":0,"functions":[]}` (**not an error**).

### 2. Inspect function interface

```bash
curl http://127.0.0.1:3000/api/functions/BAPI_USER_GETLIST
```

Returns **all parameters** of the function; each parameter has:
- `name`: parameter name (**always use this exact uppercase name when passing it**)
- `type`: `CHAR` / `INT` / `STRUCTURE` / `TABLE` / `BCD` / `DATE` ... or `ELEMENT` (see below)
- `direction`: `IMPORT` (you fill) / `EXPORT` (return value) / `TABLES` (in or out)
- `length`: character length (for CHAR/NUM/DATE etc.)
- `optional`: whether it can be omitted
- `description`: parameter description
- `fields`: for STRUCTURE/TABLE, lists the nested fields

The interface is read **live from the SAP server** (`FUNCTION_IMPORT_INTERFACE`, response field `interface_via: "fii"`), so signature changes — yours through this gateway, or someone else's in SE37 — show up **immediately**. Parameters the SDK descriptor already knows carry precise type/length/fields; a **newly added** parameter (SDK cache one step behind) is best-effort typed: built-in ABAP literals (`I`→`INT`, `STRING`, `D`→`DATE`...) map exactly, structures/tables get their field lists resolved from the DDIC, and everything else shows `type: "ELEMENT"` with the referenced object in `description` (e.g. `TYPE BAPIEXTUIDGET`). After a gateway-side write (hook drops the stale cache entry) or `POST /api/admin/reload`, the SDK view catches up and the precise type appears.

> Namespaced function names (containing `/`, e.g. `/SDF/EWA_GET_ABAP_DUMPS`) are supported.
> In URL paths, use either the raw form (`/api/functions//SDF/EWA_GET_ABAP_DUMPS`) or the
> percent-encoded form (`/api/functions/%2FSDF%2FEWA_GET_ABAP_DUMPS`); in JSON bodies
> (e.g. `func_name` of `/api/rfc`), pass the name as-is.

### 3. Read function documentation

```bash
curl 'http://127.0.0.1:3000/api/functions/BAPI_USER_GETLIST/doc?lang=EN'
```

Returns `short_text` (short description), `long_text` (full SE37 documentation, may be long), and `parameter_docs` (per-parameter descriptions). If `lang` is omitted, the `SAP_LANG` environment variable is used (default EN).

> Not all functions have long documentation. An empty `long_text` is normal — read `parameter_docs` instead.

### 4. Inspect DDIC table/structure fields

```bash
curl http://127.0.0.1:3000/api/ddic/type/BAPIRET2
```

Returns all field definitions of the DDIC object. ⚠️ Widely available for **structures** (e.g. `BAPIRET2`); for **transparent tables** (e.g. `MARA`) it depends on the target system's DDIC configuration — some systems return `NOT_FOUND`.

### 5. Inspect field semantics (data element / domain / valid values)

```bash
curl 'http://127.0.0.1:3000/api/ddic/field/BAPIRET2/TYPE?lang=EN'
```

Returns `data_element` (data element), `domain` (domain), `description`, and `fixed_values` (the domain's fixed values — especially useful for status code / type fields, telling you which values are legal).

### 6. Invoke an SAP function

```bash
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{
    "func_name": "STFC_CONNECTION",
    "inputs": {"REQUTEXT": "hello"},
    "string_outputs": {"ECHOTEXT": 255, "RESPTEXT": 255}
  }'
```

Request body fields:
- `func_name`: **required**, function name (uppercase)
- `inputs`: IMPORT scalar parameters → value. Pass strings directly, integers as numbers
- `table_inputs`: TABLES input parameters → array of rows (each row is `{field: value}`)
- `struct_inputs`: top-level IMPORT structure parameters → `{field: value}`
- `string_outputs`: EXPORT string parameters to read → max length (`null` means auto-discover)
- `int_outputs`: array of EXPORT integer parameter names to read
- `auto_outputs`: EXPORT scalar parameter names to read by their true metadata type (INT→integer, FLOAT→float, INT8→i64, BCD→string, BYTE/XSTRING→Base64)
- `table_outputs`: EXPORT tables to traverse → field list. Field item `{"name":"FIELD"}` or `{"name":"FIELD","max_len":12}`; add `"auto":true` to read that field by its true type (INT→integer, FLOAT→float, INT8→i64, BYTE/XSTRING→Base64, others→string)
- `struct_outputs`: top-level structure outputs → field list (same rules as `table_outputs`)
- `read_return`: whether to automatically read the BAPI's RETURN message table
- `timeout_secs`: timeout in seconds for this call (optional, ≥1). Omit to use the global default of 60s; relax it for slow endpoints (batch BAPIs, large table queries). On timeout returns 504
- `retry`: whether communication-class errors auto-retry on a fresh connection (optional, default `true`, up to 3 rounds). ⚠️ A retry can re-execute a call whose response was lost — pass `false` for posting-type write BAPIs to prevent double execution (retries observable via the `rfc_call_retries_total` metric). The flat port takes `?retry=false`

Response body:
- `scalars`: scalar outputs (parameter name → value; value type depends on the read method)
- `tables`: table outputs (table name → array of rows, each row `{field: value}`). Field values are strings by default; fields with `auto:true` are returned by their true type (integer/float/Base64 string)
- `structs`: top-level structure outputs (same value-type rules as `tables`)
- `return_table`: RETURN messages (if any; fields uniformly strings)

> ⚠️ **Table/structure outputs are read as strings by default.** To preserve numeric semantics, add `"auto":true` to the field; the server then selects the appropriate getter by the DDIC true type (INT/FLOAT/INT8/BYTE).

### 7. ADT REST proxy (dumps, class sources, anything Eclipse ADT exposes)

`ANY /api/adt/{path}` transparently proxies the SAP system's **ADT REST API** (`/sap/bc/adt/**` on ICF — the same API Eclipse uses). The gateway holds the credentials and handles CSRF tokens for write methods; you just call HTTP.

```bash
# List ABAP short dumps (Atom feed: error id, terminated program, user, time)
curl -H "Accept: */*" http://127.0.0.1:3000/api/adt/runtime/dumps

# Full ST22 text of a dump (take the key from the feed entry's rel="self" link)
curl -H "Accept: text/plain" \
  "http://127.0.0.1:3000/api/adt/runtime/dump/<key>/formatted"

# Read an ABAP class source (works for namespaced/long names too)
curl -H "Accept: */*" http://127.0.0.1:3000/api/adt/oo/classes/cl_runtime_error/source/main

# ADT service discovery (note: requires Accept: application/atomsvc+xml)
curl -H "Accept: application/atomsvc+xml" http://127.0.0.1:3000/api/adt/discovery
```

Behavior:
- The URL path after `/api/adt/` maps 1:1 to the ADT path (`/api/adt/runtime/dumps` → `/sap/bc/adt/runtime/dumps`). Percent-encoded characters (e.g. `%20` in dump keys) work.
- Requests: `Accept`, `Content-Type`, `If-Match`/`If-None-Match` and the body are forwarded. Responses: ADT's HTTP status, `Content-Type`, `ETag`, `Last-Modified` and body are passed through **verbatim** (mostly XML) — a 404/406 here comes from ADT itself, not the gateway.
- Write methods (POST/PUT/DELETE/PATCH): the gateway fetches and attaches the `X-CSRF-Token` + session cookie automatically and retries once on 403 (token expiry).
- Gateway-side failures use the JSON error contract: 400 `ADT_PATH_INVALID`, 502 `ADT_UNREACHABLE`, 503 `ADT_DISABLED` (empty `SAP_ADT_BASE_URL`), 504 `ADT_TIMEOUT`.
- Requires the ADT ICF service to be active in the target system (SICF). Base URL defaults to `http://<SAP_ASHOST>:50000`, override with `SAP_ADT_BASE_URL` (empty string disables).

### 8. Structured short-dump analysis (ST22)

Parsed views over the same ADT data as section 7 — you get structured JSON instead of raw XML feed / 45KB–1MB of ST22 text:

```bash
# Structured list, newest first: error_type, program, user, at, message, key
curl http://127.0.0.1:3000/api/dumps

# What KEEPS failing: dumps collapsed by (error type, terminated program)
curl http://127.0.0.1:3000/api/dumps/grouped

# One dump's parsed detail: header, termination point (include/line/procedure),
# call stack (innermost first). Use the `key` from the list/grouped response.
curl http://127.0.0.1:3000/api/dumps/20260824012009%20a4h/detail
```

- `GET /api/dumps` — query params: `from`/`to` (`yyyyMMddHHmmss`, UTC, passed through to ADT), `limit` (default 100, max 1000).
- `GET /api/dumps/grouped` — same params; returns groups sorted by count desc (ties: most recent first), each with `count` / `first` / `last` / `users` / `latest_key` / `latest_message`. A group's `latest_key` plugs straight into the detail endpoint.
- `GET /api/dumps/{key}/detail` — the gateway fetches the English rendering of the dump and parses it: `error_type`, `exception`, `program` (header table's, which can differ from the feed's terminated program on RAISE_EXCEPTION), `component` (empty when "Not assigned"), `include`/`line`/`procedure`/`main_program`, `stack[]` (position/type/program/include/line/name), and the raw `header` label→value map.
- Typical triage flow: `grouped` → pick the top group → `detail` on `latest_key` → read the failing line's source via `/api/programs/{program}/source`.
- `program` in the detail is a **class pool name** for class dumps (`ZCL_X=========CP`) — the class itself is `ZCL_X`.
- Requires ADT enabled (like section 7); these endpoints return 503 `ADT_DISABLED` when `SAP_ADT_BASE_URL` is empty. Detail parsing matches English labels — on a non-English system fields come back empty rather than wrong; fall back to the raw `/formatted` text via section 7 if you need it. A 404 on detail means the dump is gone or the release has no detail resource (7.50 has the feed but not per-dump details).

`GET /api/functions/{name}/source?prologue=true` (also under this "save round trips" theme) returns the source plus a dependency prologue: every `CALL FUNCTION 'X'` target resolved to a compact signature block (`prologue.text`, ABAP-comment style), so one call gives you the code *and* the contracts of what it calls. Failures stay visible as `FUNCTION X -- 接口读取失败` lines rather than being dropped.

### 9. Code modification (write orchestration)

Edit functions / classes / programs / interfaces / includes / function groups / CDS views. The gateway runs the full ADT write sequence — **establish stateful session → LOCK → PUT source → UNLOCK → activate** — inside one HTTP request; the lock handle never crosses requests (ADT locks are bound to the ABAP session, so a cross-request handle is dead on arrival).

`{type}` is one of `prog` (program/report), `incl` (include), `class`, `intf` (interface), `func` (function module; the group is resolved automatically — RFC search first, ENLFDIR fallback for non-remote FMs — or pass `"group"` explicitly), `fugr` (function group), `cds` (CDS/DDLS view; source = DDL text), `dcl` (CDS Access Control; source = DCL text), `bdef` (RAP Behavior Definition; source = BDL text), `srvd` (RAP Service Definition; source = SRVD text), `srvb` (RAP Service Binding — metadata-only; create with `service_definition`, optional `binding_type`/`binding_version`/`binding_category`, then `POST`/`DELETE /api/objects/srvb/{name}/publish`), `msag` (Message Class — structured entries via `GET`/`PUT /api/objects/msag/{name}/messages`, or initial `messages[]` on create), `tabl` (DDIC transparent table; source = `define table` DDL) / `stru` (DDIC structure; source = `define structure` DDL) — both lock-free, see the note below, `package` (create/delete only — packages have no source).

```bash
# AI-style editing (recommended): unique find-and-replace + activate
curl -X POST http://127.0.0.1:3000/api/objects/prog/ZMY_REPORT/replace \
  -H "Content-Type: application/json" \
  -d '{"old_string":"WRITE 'old'.","new_string":"WRITE 'new'."}'

# Full-source write
curl -X PUT http://127.0.0.1:3000/api/objects/class/ZCL_FOO/source \
  -H "Content-Type: application/json" \
  -d '{"source":"CLASS zcl_foo DEFINITION ... ENDCLASS."}'

# Read an object's source back (original casing; works for every source type)
curl http://127.0.0.1:3000/api/objects/intf/ZIF_FOO/source

# Create + fill + remote-enable a function module in ONE call, then call it via /api/rfc
curl -X POST http://127.0.0.1:3000/api/objects/func/Z_CALC/create \
  -H "Content-Type: application/json" \
  -d '{"description":"calculator","group":"ZMATH","rfc_enabled":true,
       "source":"FUNCTION z_calc IMPORTING VALUE(iv_a) TYPE i VALUE(iv_b) TYPE i EXPORTING VALUE(ev_sum) TYPE i.\n  ev_sum = iv_a + iv_b.\nENDFUNCTION."}'
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{"func_name":"Z_CALC","inputs":{"IV_A":20,"IV_B":22},"auto_outputs":["EV_SUM"]}'
# → {"scalars":{"EV_SUM":42},...}

# Function module on an older release (7.52): create the GROUP first, then the module
# (the group insert carries devclass/transport — skip them and the group lands in $TMP)
curl -X POST http://127.0.0.1:3000/api/objects/fugr/ZMATH/create \
  -H "Content-Type: application/json" \
  -d '{"description":"math helpers","devclass":"ZMATH","transport":"A4HK900123"}'
curl -X POST http://127.0.0.1:3000/api/objects/func/Z_CALC/create \
  -H "Content-Type: application/json" \
  -d '{"description":"calculator","group":"ZMATH","devclass":"ZMATH","transport":"A4HK900123",
       "rfc_enabled":true,"source":"FUNCTION z_calc.\nENDFUNCTION."}'
# Immediately invocable via /api/rfc — new names are a cache miss and get fetched
# live; the write hook also drops any stale SDK cache entry for this name.

# Delete an object (a fugr delete removes its function modules too)
curl -X DELETE "http://127.0.0.1:3000/api/objects/func/Z_CALC?group=ZMATH"

# Syntax check WITHOUT writing (source is sent inline, nothing is stored)
curl -X POST http://127.0.0.1:3000/api/objects/prog/ZMY_REPORT/syntax \
  -H "Content-Type: application/json" \
  -d '{"source":"REPORT zmy_report.\nWRITE 1."}'
```

- **`doc` field (func only, v0.14)**: `create`/`PUT source`/`replace` accept `doc` — consumer-facing Markdown documentation stored on the registry entry and rendered in the OpenAPI catalog. Docs travel with the code: re-writing with a new `doc` updates the entry; omitting it keeps the existing one. (SE37 long text has no remote-write channel on current releases — the registry entry IS the documentation store.)
- **Post-write consistency (v0.14 + v0.15 + v0.18.1)**: successful func writes/deletes clear the gateway's metadata cache, drain idle RFC connections, and (since v0.18.1) remove the function's entry from the SDK's SYSID-keyed process-global descriptor cache (`RfcRemoveFunctionDesc` — the only layer a connection swap cannot refresh). Since v0.15 the **contract side is always fresh**: `GET /api/functions/{n}`, `POST /api/invokes/{alias}` contract derivation, the OpenAPI catalog and MCP `get_function_interface` all read the interface live from the SAP server (`FUNCTION_IMPORT_INTERFACE`) — signature changes (including delete+recreate, or edits made directly in SE37) show up immediately. Since v0.18.1 the **execution side follows for gateway-made changes**: a delete+recreate with a new signature is immediately invocable with the new parameters (A4H-verified end to end). The only remaining gap is a signature changed **outside** the gateway (direct SE37 edit) after the function was already invoked: the SDK still holds the old marshaling view. The gateway detects this (contract vs SDK view) and refuses instead of guessing: `POST /api/invokes/{alias}` → `409 SIGNATURE_STALE`, and `/api/rfc` parameter errors carry a `POST /api/admin/reload` hint — reload removes the stale entry, no process restart needed. Body/logic edits are NOT affected (values pass through live connections); only the parameter list is cached. tabl/stru writes/deletes also clear the gateway's DDIC field cache (`GET /api/ddic/type/{n}`).
- `replace` body: `old_string` / `new_string` (+ optional `transport`, `activate` (default true), `group`, `rfc_enabled`, `doc`). `old_string` must match **exactly one** place (0 → read the current source first; >1 → include more context lines; `\r\n`/`\n` differences are normalized automatically). Empty `old_string` only works on an empty object.
- `PUT /source` body: `source` (full text), plus the same optional fields.
- `syntax` body: `source`. Returns `issues[]` with `severity` (E/W/…), `line`, `offset`, `text`.
- Response `activated.success` is the **logical** result: an activation failure is HTTP 200 with `activated.messages[]` / `problems[]` ("Line N: text") — read them, fix the source, retry. Transport errors (network, session) are 4xx/5xx as usual.
- Lock conflict (someone else editing) → 409 `OBJECT_LOCKED` with SAP's own message. A different conflict looks like HTTP 500 `ExceptionResourceSaveFailure` with *"… is already locked in request ED1K… of user X"*: the object is already recorded in another transport, so **pass that request number as `transport`** — a new request cannot adopt it.
- **`tabl`/`stru` writes are lock-free (etag optimistic concurrency)**: source-based DDIC objects (transparent tables and structures) don't use ADT edit locks at all — the gateway writes them as GET etag → PUT (`If-Match`) → activate, so there is no stateful session and no 423 `InvalidLockHandle` family on this path. A concurrent modification between your read and write surfaces as 412 `ETAG_CONFLICT` — re-read the source and retry. Sources are DDL text (`define table ...` for tables, `define structure ...` for structures — the structure only needs `@EndUserText.label` + `@AbapCatalog.enhancement.category`; the table additionally needs `@AbapCatalog.tableCategory`, `@AbapCatalog.deliveryClass`, `@AbapCatalog.dataMaintenance`). A missing annotation is rejected with "Can't save due to errors in source; execute check for details" (run `POST .../syntax` to see which). ⚠️ Other DDIC types (domains, data elements, table types) are **structure-editor objects with no text source** on current releases — they are not supported by these endpoints; create them with the raw-proxy recipes in the subsection below instead.
- **Function module signatures are writable via source (SEDI form)**: write the parameters **inline in the FUNCTION statement** — `FUNCTION zfm IMPORTING VALUE(iv) TYPE i EXPORTING VALUE(ev) TYPE i.` … `ENDFUNCTION.` — the signature registers in the FM interface (verified end-to-end). The gateway also accepts the classic `*" IMPORTING ...` comment block (as returned by `/api/functions/{n}/source`) and converts it automatically. ⚠️ Exception: modules that are (or ever were) **rfc_enabled** have a frozen interface — source writes succeed but parameter changes are ignored; delete + recreate to change the signature (cheap with `create` + `rfc_enabled`).
- **`rfc_enabled: true`** (create/`PUT source`/`replace`, func only): after the source write, the gateway PUTs the module metadata (`fmodule:processingType="rfc"`, description carried over — the PUT replaces the whole document) under the same lock. The new FM is immediately callable through `POST /api/rfc`.
- **Description gate (write-time enforcement)** — agents used to create objects without descriptions; the gateway now blocks that at write time instead of trusting prompts:
  - **create** (`POST .../create`, and the `create:true` auto-create on `PUT .../source` / `replace`): `description` is **mandatory outside `$TMP`** — empty → `400 CREATE_DESC_REQUIRED`; a lazy description that just copies the object name → `400 CREATE_DESC_NAME_ONLY`. Empty description + `$TMP` is allowed and defaults to the object name (SE80 local-object convention; the response carries `"description_defaulted": true`). Write the business meaning ("sales order header"), never the name.
  - **tabl / stru / cds source writes**: the SE11 short text of a table/structure/CDS view comes from `@EndUserText.label` in the DDL — writes whose DDL lacks it are rejected with `400 DDL_LABEL_REQUIRED` (`$TMP` objects pass with a visible warning). Always include `@EndUserText.label : '业务描述'` in the DDL header.
  - **class / intf source writes** (main source — covers create-with-source, `PUT source`, `replace`): every **public** `METHODS`/`CLASS-METHODS` declaration must carry an ABAP Doc shorttext — `"! <p class="shorttext">描述</p>` directly above the declaration; missing ones → `400 METHOD_DOC_REQUIRED` listing the names. Protected/private methods are not enforced; `REDEFINITION` is exempt (short text inherited). In ADT, member short texts live in the ABAP Doc source (there is no separate metadata write channel), so this lint covers every point where a method is born.
  - **func description after the fact**: `PUT .../source` / `replace` accept `description` (func only, without `create`) — the gateway updates the FM short text via a metadata PUT under the same lock (`description_set: true/false` in the outcome, failure degrades to a warning). Other types have no post-create description channel — pass `description` only with `create:true` or on func, else `400 DESCRIPTION_UPDATE_UNSUPPORTED`.
  - Package/object **import paths are exempt** (restore semantics — a snapshot restore must not fail on legacy objects missing descriptions).
  - **Verify after writing**: `GET /api/objects/{type}/{name}/meta` returns `description` (null = missing) — one GET answers "did my description actually stick?".
- **Creation is ADT-first**: `POST /api/objects/{type}/{name}/create` (body: `description` required, optional `devclass` default `$TMP`, `transport`, `software_component` (package only; default ladder ZLOCAL→LOCAL→HOME), and `source` for a first write+activate in one call). The gateway posts the standard ADT objectcreation XML (the Eclipse/vscode_abap_remote_fs/vibing-steampunk contract); `prog`/`func` fall back to the RFC RPY insert path when ADT fails. `func` auto-creates its `fugr` when the group is missing (ADT path — this also works on ABAP Cloud trials, where the RFC group-insert registers nothing in TADIR). Even smoother: `PUT .../source` and `POST .../replace` accept `"create": true` + `"description"` — when the object is missing, the gateway creates the shell and retries automatically. Deleting a just-created shell is one `DELETE` away. ⚠️ `create: true` is only verified for `prog` / `class` / `incl` / `intf`; on 7.52 a `func` PUT answers **405 `ResourceMethodNotSupported`** (the route is absent, retrying does not help) — use `POST /api/objects/func/{name}/create`, see the 7.52 note below.
- Writes need ADT enabled; a failed write still attempts UNLOCK so no orphan lock is left behind.
- **Match tolerance in `replace`** (in order): exact → CRLF/LF normalization → trailing-`\n` trim (last-line anchors) → **case-insensitive unique match**. SAP stores the source in its original case while some read paths used to return an uppercased view — the fallback absorbs that drift. Multiple case-insensitive hits still fail with a count.
- **Reads return the original case**: `/api/programs/{name}/source` now requests `WITH_LOWERCASE` — what you read is what is stored, so anchors taken from a previous read always match. `GET /api/objects/{type}/{name}/source` (ADT channel) is the canonical read for the new types and for function modules (SEDI form, matching what writes expect).
- **Read-only deployments**: the deployer may run the gateway with `SAP_READ_ONLY=1` — write endpoints (`PUT .../source`, `POST .../replace`, `POST .../create`, `DELETE`, non-read `/api/adt` methods) then return 403 `READ_ONLY`. This is intentional: don't retry writes, stick to reads and `POST .../syntax` (still allowed, nothing is stored). Read-semantic POSTs stay available too: validate-before-create `POST /api/objects/validate` and delete pre-check `POST /api/objects/delete-check` (both zero-write); `POST /api/quickfixes/apply` is a write → 403. `POST /api/rfc` is unaffected by the switch.

### Post-write activation checklist (mandatory)

The most common silent failure in agent-driven ABAP work: the write returned 200, nobody read `activated.success`, and the object stays inactive — the next test/run then fails with a confusing "inactive version" error. After EVERY source write (`PUT .../source`, `POST .../replace`, `POST .../create` with `source`):

1. **Read `activated.success` in the write response** — HTTP 200 does NOT mean activated. `success:false` → read `problems[]` / `activated.messages[]`, fix the source, retry the write.
2. **Don't write source via raw `/api/adt/**` PUT** — use `/api/objects/{type}/{name}/source` (activates in the same request, `activate` defaults to true). Raw ADT writes are only for the structure-editor objects (doma/dtel/ttyp, subsection below) — and those MUST be followed by the activation POST.
3. **Unsure whether the last write activated?** Verify before moving on: `GET /api/objects/{type}/{name}/meta` → `active` must be `true` (section 10; this is the read-side answer to "did my activation fail?").
4. **Unsure whether the description stuck?** Same meta GET → `description` must be non-null (empty/null means the object is anonymous in SE11 — fix the DDL label / FM description before moving on).
5. **Session-end sweep**: list inactive objects and activate any leftovers of **your own** writes — never mass-activate objects you didn't touch:

```bash
curl http://127.0.0.1:3000/api/adt/activation/inactiveobjects

curl -X POST "http://127.0.0.1:3000/api/adt/activation?method=activate&preauditRequested=true" \
  -H "Content-Type: application/xml" -H "Accept: */*" \
  -d '<?xml version="1.0" encoding="UTF-8"?><adtcore:objectReferences xmlns:adtcore="http://www.sap.com/adt/core"><adtcore:objectReference adtcore:uri="/sap/bc/adt/oo/classes/zcl_mine" adtcore:name="ZCL_MINE"/></adtcore:objectReferences>'
```

### 10. Package export & object metadata verbs (abapGit absorption, v0.21)

**Package snapshot** — serialize a package (and its subpackages) into an abapGit-style file tree, delivered as a zip the agent can commit straight to git, diff against local files, or keep as a backup:

```bash
# Preview the inventory first (JSON manifest, no source reads, fast)
curl 'http://127.0.0.1:3000/api/export/package/ZAGT_TEST?manifest=true'
# → {"format":"sap-for-agents-export/1","folder_logic":"full","objects":[{type,name,package,path,status,author,...}],"packages":[...]}

# Full export (zip: .abapgit.xml + export_manifest.json + src/<pkg>/ tree)
curl 'http://127.0.0.1:3000/api/export/package/ZAGT_TEST' -o zagt_test.zip
# → application/zip; tree: src/<pkg>/{name}.{prog|incl|clas|intf|func}.abap, {name}.{tabl|stru|cds}.ddl, package.devc.xml

# Recursion defaults on (TDEVC child packages, BFS depth 10); cap the blast radius:
curl 'http://127.0.0.1:3000/api/export/package/ZFOO?recurse=false&max_objects=200'
```

- **File naming follows abapGit conventions** (filename logic + FULL folder logic, lowercase, namespace `/NS/` → `#ns#`): the source files are abapGit-*source*-compatible. Metadata XML (TPOOL/SOTR/VSEOCLASS) is **not** generated yet — the tree is **not abapGit-importable** yet (import is the planned phase 2; the zip also carries the gateway's own `export_manifest.json` listing every object with author/status/skip-reason — gaps stay visible, never silently dropped).
- **Coverage**: R3TR PROG (incl split from programs via `REPOSRC.SUBC='I'`), CLAS, INTF, FUGR (the whole group-include set — TOP/UXX/U01-99/custom — enumerated via the repository environment service; files are named by include since the FM↔include mapping lives in `ENLFDIR`, a pooled table that `RFC_READ_TABLE` refuses to read), DDLS, TABL (structures split via `DD02L.TABCLASS='INTAB'`), DEVC (`package.devc.xml` per package). Other R3TR types are listed as `status:"skipped"` in the manifest.
- Per-object source read failures do **not** fail the export — the manifest entry carries the `error` and the rest ships.
- A GET is a read: allowed on `read_only` deployments, inherits auth/rate-limit/scoping (`/api/s/{system}/export/package/...`). Unknown package → `404 PACKAGE_NOT_FOUND`; more than `max_objects` (default 500, ≤2000) → `400 EXPORT_TOO_LARGE`.
- Zip root carries a minimal abapGit-recognizable `.abapgit.xml` (`FOLDER_LOGIC=FULL`) — for forward compatibility, not for import.

**Object metadata verbs** — probe before you write; one round trip returns everything:

```bash
curl 'http://127.0.0.1:3000/api/objects/prog/ZFOO/meta'
# → {"type":"prog","name":"ZFOO","exists":true,"locked":false,"lock_mode":"adt_lock",
#     "active":true,"active_check":"adt","changed_by":"DEVELOPER","changed_by_via":"adt",
#     "author":"DEVELOPER","author_via":"tadir",...}
```

- `exists` — ADT base-GET probe; `false` short-circuits the rest of the fields (no error raised).
- `description` — the object's short text from the same ADT node (`adtcore:description`); `null` = missing (anonymous object). This is the verification half of the write-time description gate: after creating a table/structure/class/FM, one meta GET answers whether the description actually landed.
- `locked` — non-destructive probe (LOCK succeeds → immediately UNLOCK, session discarded): `false` = writable now; `true` = someone else holds it (`lock_message` carries SAP's own reason, EU510). `null` for objects without editor locks: tabl/stru (`lock_mode:"etag"` — they use etag optimistic concurrency) and package (`lock_mode:"none"`).
- `lock_probe_degraded` — `true` when the lock probe could not run (session-creation rejection under ICM pressure etc.): `locked` answers `null`, `lock_message` carries the reason, and every stateless field (`exists`/`active`/`changed_by`/…) is still fully populated — the endpoint answers 200 instead of failing wholesale. The lock probe is the ONLY field that needs a stateful session; this is the "visible gap, not silent" discipline applied to the meta surface.
- `active` — `true` when no pending inactive version exists. Primary source is the ADT object node itself (`adtcore:version`, `active_check:"adt"` — one GET with the existence probe, A4H-verified semantics: write-without-activate → `"inactive"`); when the attribute is absent, falls back to `REPOSRC` (`active_check:"reposrc"`, prog/incl/fugr); anything else returns `null` + `active_check:"unsupported_type"`. This is the read-side answer to "did my last activation fail?" (writes already carry `activated.success`).
- `changed_by`/`changed_on` — last modifier from the ADT object node (`adtcore:changedBy/changedAt`, all types — including func, whose REPOSRC mapping is pooled-table-unreachable); falls back to `REPOSRC` for prog/incl/fugr when the attribute is absent. `author`/`created_on` — TADIR creation info, available for every type. `*_via` fields say which channel answered (`adt` / `reposrc` / `tadir` / `none`).
- func: group resolution = RFC search (which lists remote-callable FMs only — SAP's semantic boundary, not a defect) with an ENLFDIR fallback (`v1.0.x`), so `exists` is accurate for **non-remote** FMs too; pass `?group=` to skip resolution entirely.


**Single-object export** (v0.26) — snapshot ONE object as an abapGit file set, without dragging the whole package. The artifact is the accuracy contract: abapGit XML carries metadata + source, so edits happen on top of it and imports go back from it:

```bash
# JSON (default): file set + sha256 + warnings + meta — agents drop it on disk and commit straight to git
curl 'http://127.0.0.1:3000/api/export/object/class/ZCL_FOO'
# zip: abapGit-layout file set (merges into a repo tree)   |   xml: just the main XML text
curl '.../api/export/object/class/ZCL_FOO?format=zip' -o zcl_foo.zip
curl '.../api/export/object/ddls/ZC_VIEW?format=xml'
```

- **Hybrid engine** (`engine=auto|abapgit|native`):
  - `abapgit` engine — when the SAP system has abapGit installed (auto hits this by default): the gateway drives `zcl_abapgit_objects=>serialize` through a temp classrun class, so the output IS abapGit's own serialization — byte-perfect, and type coverage = every type abapGit supports (100+). Zero runtime dependency: systems without abapGit fall back automatically; `read_only` systems fall back too (classrun is a write — explicit `engine=abapgit` there answers 409).
  - `native` engine — always available: source files for every source-bearing type; metadata XML ships for ddls first (other gaps are explicit `warnings[]`, never silent). TABL/STRU native shape is the ADT DDL source.
- `func` input auto-resolves the function group — both engines emit the whole group's file set (abapGit semantics: FM signatures live inline in the group XML's `FUNCTIONS` section).
- Response: `{format:"sap-for-agents-object-export/1", engine, type, name, group?, package, folder:"src/{pkg}/", files:[{path, content, bytes, sha256}], warnings[], meta}` — `meta` is the same payload as `GET /api/objects/{type}/{name}/meta`.
- Two exports of the same object are byte-stable; file content passes through base64 on the classrun channel (the classrun output escapes `&` — measured on A4H — and base64 is immune).
- `GET /api/systems` cards carry `abapgit: true|false|null` (probe cache; `null` = not probed yet, first export probes it).
- Zero SAP-side development, zero residue: the abapgit engine calls the installed library via a temp classrun class (created and deleted per call) — that is orchestration, not ABAP development and not an install requirement.

### 11. Package import (abapGit deserialization model, v0.21)

Install an exported zip back into the system — the reverse of section 10. The gateway ports abapGit's four deserialization mechanisms onto its own write pipeline:

```bash
# Preflight first (zero writes): parse + probe existence + plan
curl -X POST 'http://127.0.0.1:3000/api/import/package/ZRESTORE?dry_run=true' \
  -H "Content-Type: application/zip" --data-binary @zagt_test.zip
# → {"format":"sap-for-agents-import/1","dry_run":true,"objects":[{type,name,package,exists,action}],"packages":[...],"skipped_unsupported":[...]}

# Real import (creates missing packages, writes all inactive, then activates in order)
curl -X POST 'http://127.0.0.1:3000/api/import/package/ZRESTORE' \
  -H "Content-Type: application/zip" --data-binary @zagt_test.zip
# → objects:[{action:"created|updated|skipped_exists|skipped_unchanged|failed",
#     activated:"activated|activation_failed|retried|inactive", problems:[...], real_package?}], summary:{...}

# Leave everything inactive for manual review / staged activation
curl -X POST '.../api/import/package/ZRESTORE?activate=false' --data-binary @zagt_test.zip
```

- **Input format**: the gateway's own export zip (`sap-for-agents-export/1`, section 10) — round-trip guaranteed. Arbitrary abapGit-repo XML/AFF import (VSEOCLASS/TPOOL/SOTR metadata channels) is **phase 3**, not here.
- **Package remap (PREFIX-style)**: manifest root package → `{devclass}` in the path; subpackages → `{devclass}_{leaf}` (object names unchanged). Missing packages are created first (parent before child). The manifest's `folder_logic` must be FULL (gateway exports always are).
- **Dependency-ordered creation** (abapGit's korrnum/graph model, reduced to our types): packages → FUGR shells → tabl/stru → cds → intf → class → prog → incl → group-includes. Per-object failures don't abort the batch — the result manifest carries each error.
- **Two-phase activation** (abapGit's "create everything, then mass-activate" semantics, adapted to per-object ADT activation): every write runs `activate:false`; after all writes, activation runs in phase order (ddic → cds → intf → class → prog → incl → group-includes) **with a retry pass** for failures — forward references inside one import self-heal. `?activate=false` keeps everything inactive for staged review.
- **Overwrite semantics**: `?overwrite=true` (default) updates existing objects in place; `false` skips them (`action:"skipped_exists"`). ⚠️ **SAP object names are global**: importing into package B while the same-named object still lives in package A updates A's object in place (there is no package move) — the result's `real_package` field reports where each updated object actually landed. Snapshot→restore flows should delete the originals first (then dry_run shows `action:"created"` for everything).
- **dry_run** (`?dry_run=true`) is a true preflight: zero writes (the read-only guard even exempts it), reports exists/action per object and packages to be created.
- read_only deployments block import (`403 READ_ONLY`) except dry_run; runtime mode blocks it entirely; request body capped at 32 MB.

### Function groups & function modules (7.52 notes)

Verified on SAP_BASIS 7.52 / EHP8 — the paths that actually work when the ADT-only story above does not:

- **`func` cannot be created through a source PUT.** `PUT /api/objects/func/{n}/source` with `"create": true` returns 405 `ResourceMethodNotSupported` every time (the object-level source route does not accept PUT on this release). `POST /api/objects/func/{n}/create` with `group` + `devclass` + `transport` + `rfc_enabled` + `source` does create + write + activate + remote-enable in one call.
- **Create the `fugr` first, with `devclass` and `transport`.** `POST /api/objects/fugr/{g}/create` answers with an ADT error on this release and the gateway falls back to the RPY insert — which is the good path: RPY sets `TRDIR-UCCHECK = 'X'`. A group that exists *without* that flag makes every module in it fail activation with "program is not Unicode-compatible". Check `TRDIR-UCCHECK` after creating; if it is empty, `DELETE` the group and recreate it so the RPY path runs.
- **`TADIR` has no `FUNC` row for modules created this way** — `OBJECT='FUNC' AND DEVCLASS=<package>` comes back empty even for modules that have existed for years. This is normal, not a failed registration: abapGit serializes function groups from `ENLFDIR` + group membership, so push/pull still sees the module. Don't try to patch `TADIR`.
- **A new module is invocable immediately; a changed parameter list needs no restart either.** A brand-new function name is a cache miss in the SDK's descriptor cache and gets fetched live (A4H-verified). Gateway-made signature changes drop the stale SDK cache entry at write time (`RfcRemoveFunctionDesc`). Only a signature changed **outside** the gateway (SE37) after the function was already invoked stays stale — `POST /api/admin/reload` fixes it; `GET /api/functions/{n}` reads live either way.
- **Source must be complete SEDI shape**: `FUNCTION z_x.` *with* the terminating period, and a closing `ENDFUNCTION.`. Without the period the scanner swallows the following statement; without `ENDFUNCTION.` the save reports an unclosed `FUNCTION`.
- **`TABLES x STRUCTURE y` inside the signature comment block trips the 7.52 save scanner** (`Parameter x declares no type`), while `TYPE <table type>` is rejected because `TABLES` parameters need a table type. Write the ADT canonical form instead — inline `TABLES OPTIONS LIKE /SAPDS/RFC_DB_OPT`, exactly as `GET /api/adt/functions/groups/{g}/fmodules/{fm}/source/main` returns it; that form saves and activates in one shot and leaves the RFC contract unchanged.
- Member includes of a function group cannot be written through `programs/incl` (SAP answers "this syntax cannot be used for the object name") — go through the `func` resource.

### Structured DDIC types (doma / dtel / ttyp) via the raw proxy

Domains, data elements and table types are **structure-editor objects** (no text source), so the `/api/objects` pipeline above does not cover them. They are creatable through the raw ADT proxy with the same philosophy as everything else — **the creation document IS the object document**: POST it to the collection, activate, and (lock-free) DELETE. All templates below verified end-to-end on ABAP Platform 816 (create → activate → `version="active"` → usable in ABAP → delete).

```bash
# 1) Create — POST the object document to the collection
curl -X POST http://127.0.0.1:3000/api/adt/ddic/domains \
  -H "Content-Type: application/*" -H "Accept: */*" -d @domain.xml

# 2) Activate — same activation service as everything else
curl -X POST "http://127.0.0.1:3000/api/adt/activation?method=activate&preauditRequested=true" \
  -H "Content-Type: application/xml" -H "Accept: */*" \
  -d '<?xml version="1.0" encoding="UTF-8"?><adtcore:objectReferences xmlns:adtcore="http://www.sap.com/adt/core"><adtcore:objectReference adtcore:uri="/sap/bc/adt/ddic/domains/zmy_dom" adtcore:name="ZMY_DOM"/></adtcore:objectReferences>'

# 3) Delete (lock-free, like tabl/stru)
curl -X DELETE http://127.0.0.1:3000/api/adt/ddic/domains/zmy_dom
```

**Domain** (`ddic/domains`; CHAR(10)) — root `doma:domain`, content carries the type:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<doma:domain xmlns:doma="http://www.sap.com/dictionary/domain" xmlns:adtcore="http://www.sap.com/adt/core"
  adtcore:description="my domain" adtcore:name="ZMY_DOM" adtcore:type="DOMA/DD">
  <adtcore:packageRef adtcore:name="$TMP"/>
  <doma:content>
    <doma:typeInformation><doma:datatype>CHAR</doma:datatype><doma:length>000010</doma:length><doma:decimals>000000</doma:decimals></doma:typeInformation>
    <doma:outputInformation><doma:length>000010</doma:length><doma:style>00</doma:style><doma:conversionExit/><doma:signExists>false</doma:signExists><doma:lowercase>false</doma:lowercase><doma:ampmFormat>false</doma:ampmFormat></doma:outputInformation>
    <doma:valueInformation><doma:valueTableRef/><doma:appendExists>false</doma:appendExists><doma:fixValues/></doma:valueInformation>
  </doma:content>
</doma:domain>
```

**Data element** (`ddic/dataelements`; references a domain) — root is `blue:wbobj` (namespace differs from domains!), child `dtel:dataElement`; all four label groups (short/medium/long/heading, each Label + Length + MaxLength) are required:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<blue:wbobj xmlns:blue="http://www.sap.com/wbobj/dictionary/dtel" xmlns:adtcore="http://www.sap.com/adt/core"
  xmlns:dtel="http://www.sap.com/adt/dictionary/dataelements"
  adtcore:description="my element" adtcore:name="ZMY_ELEM" adtcore:type="DTEL/DE">
  <adtcore:packageRef adtcore:name="$TMP"/>
  <dtel:dataElement>
    <dtel:typeKind>domain</dtel:typeKind><dtel:typeName>ZMY_DOM</dtel:typeName>
    <dtel:dataType>CHAR</dtel:dataType><dtel:dataTypeLength>000010</dtel:dataTypeLength><dtel:dataTypeDecimals>000000</dtel:dataTypeDecimals>
    <dtel:shortFieldLabel>Id</dtel:shortFieldLabel><dtel:shortFieldLength>10</dtel:shortFieldLength><dtel:shortFieldMaxLength>10</dtel:shortFieldMaxLength>
    <dtel:mediumFieldLabel>My Element</dtel:mediumFieldLabel><dtel:mediumFieldLength>15</dtel:mediumFieldLength><dtel:mediumFieldMaxLength>20</dtel:mediumFieldMaxLength>
    <dtel:longFieldLabel>My Element</dtel:longFieldLabel><dtel:longFieldLength>20</dtel:longFieldLength><dtel:longFieldMaxLength>40</dtel:longFieldMaxLength>
    <dtel:headingFieldLabel>My Element</dtel:headingFieldLabel><dtel:headingFieldLength>25</dtel:headingFieldLength><dtel:headingFieldMaxLength>55</dtel:headingFieldMaxLength>
    <dtel:searchHelp/><dtel:searchHelpParameter/><dtel:setGetParameter/><dtel:defaultComponentName/>
    <dtel:deactivateInputHistory>false</dtel:deactivateInputHistory><dtel:changeDocument>false</dtel:changeDocument>
    <dtel:leftToRightDirection>false</dtel:leftToRightDirection><dtel:deactivateBIDIFiltering>false</dtel:deactivateBIDIFiltering>
  </dtel:dataElement>
</blue:wbobj>
```

**Table type** (`ddic/tabletypes`; standard table of a data element) — `rowType` and `primaryKey` children are fully required (`builtInType`, `kind`, …):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<ttyp:tableType xmlns:ttyp="http://www.sap.com/dictionary/tabletype" xmlns:adtcore="http://www.sap.com/adt/core"
  adtcore:description="my table type" adtcore:name="ZMY_TT" adtcore:type="TTYP/DA">
  <adtcore:packageRef adtcore:name="$TMP"/>
  <ttyp:rowType>
    <ttyp:typeKind>dataElement</ttyp:typeKind><ttyp:typeName>ZMY_ELEM</ttyp:typeName>
    <ttyp:builtInType><ttyp:dataType>CHAR</ttyp:dataType><ttyp:length>000010</ttyp:length><ttyp:decimals>000000</ttyp:decimals></ttyp:builtInType>
    <ttyp:rangeType/>
  </ttyp:rowType>
  <ttyp:initialRowCount>00000</ttyp:initialRowCount>
  <ttyp:accessType>standard</ttyp:accessType>
  <ttyp:primaryKey ttyp:isVisible="true" ttyp:isEditable="true"><ttyp:definition>standard</ttyp:definition><ttyp:kind>nonUnique</ttyp:kind><ttyp:components ttyp:isVisible="false"/><ttyp:alias/></ttyp:primaryKey>
  <ttyp:secondaryKeys ttyp:isVisible="true" ttyp:isEditable="true"><ttyp:allowed>notSpecified</ttyp:allowed></ttyp:secondaryKeys>
</ttyp:tableType>
```

Tips:

- A rejected document names exactly what's missing ("System expected the element '…'") — add it and retry; two or three iterations converge.
- To modify an existing object: `GET` the document, edit the XML, `PUT` it back (same etag conventions as tabl/stru).
- To learn the full shape of anything: `GET /api/adt/ddic/<collection>/<existing-name>` and copy from a live object (e.g. `domains/char10`, `dataelements/mtext_d`, `tabletypes/string_table`).
- **Classic SE11 views have no usable path here**: `RPY_VIEW_INSERT` pops a dialog (`DYNPRO_SEND_IN_BACKGROUND`, background-unsafe) and ADT `ddic/views` is for **external HANA views** only. Use a CDS view entity (`POST /api/objects/cds/{name}/create`) instead — that is the modern replacement and fully supported.


**Single-object import** (v0.26) — install ONE object's file set back. Mirror of the export: JSON/zip/raw-XML in, write pipeline + read-back verification out:

```bash
# JSON: files map (pass the export JSON's files straight back; `xml` field alone also works for edited XML)
curl -X POST 'http://127.0.0.1:3000/api/import/object/ZTARGET?overwrite=true&activate=true' \
  -H "Content-Type: application/json" \
  -d '{"type":"clas","name":"ZCL_FOO","files":{"src/zfoo/zcl_foo.clas.abap":"...","src/zfoo/zcl_foo.clas.xml":"..."}}'
# zip (symmetric with package import)   |   raw XML text (only ddls/tabl/stru are self-contained)
curl -X POST '.../api/import/object/ZTARGET' -H "Content-Type: application/zip" --data-binary @zcl_foo.zip
curl -X POST '.../api/import/object/ZTARGET' -H "Content-Type: application/xml" --data-binary @zsobj_demo.tabl.xml
```

- **Two engines** (`engine=native|abapgit`, default `native`):
  - **native** (default, always available) — never calls abapGit's deserialize: parse → existing write pipeline (create-if-missing → write → activate, dry_run supported) → **read-back verification**: the response carries `readback:{matches_input, reconstructed?, source_sha256}` — the "SAP read-back is the truth" workflow, productized. The gateway's write hooks (registry auto-registration, SDK descriptor-cache invalidation) fully apply.
  - **abapgit** (optional; system must have abapGit installed) — drives `zcl_abapgit_objects=>deserialize` **in-process** through a temp classrun class: the same code the GUI runs, so every in-process classic API is available — group includes via `INSERT REPORT`, class inheritance metadata via SEO, MSAG via classic DDIC, and DDIC names the ADT channel rejects (A4H cloud-dev flavor's "Select a shorter name" wall: an 18-character structure imports fine here). Repo-driven like the GUI: no repo → temp offline repo (created and deleted per call); existing offline repo → reused (GUI Import-zip semantics: its remote file set is replaced); existing ONLINE repo → `files` mode refuses (protects the git-bound repo state — use `mode=pull`).
  - `mode=pull` (abapgit engine only): `refresh()` + `deserialize()` on the package's online repo — the GUI Pull button as an API. Pulls the full remote file set from the git URL **inside SAP** and deserializes it in dependency order with one batched activation at the end (cross-references resolve; body may be empty — the input files are ignored).
  - Overwrite decisions (`is_checks-overwrite`) are auto-answered **yes** — the automated form of the GUI confirmation dialog. `activate=false` is not expressible (activation is deserialize's internal tail step) — a warning says so; cross-referenced objects left inactive by a failed batch are **created** (inactive) and converge via a later activation sweep.
  - The trade-off, stated plainly: the abapgit engine bypasses the gateway's write hooks — after importing FUGR/FUNC through it, `POST /api/admin/reload` refreshes the SDK descriptor cache (the response warns about this).
- Family semantics (native engine): CLAS/INTF/PROG write the main source; DDLS writes `.ddls.asddls`; TABL rebuilds `define table` DDL from the abapGit XML's DD03P fields (DD09L technical settings are not expressible in DDL → warning); FUGR = group shell + each FM from the group XML (`REMOTE_CALL=R` → `rfc_enabled`; classic comment-block sources are converted to SEDI by the write pipeline).
- Known boundaries — all explicit `warnings[]`, never silent: TPOOL / CLAS method descriptions / SOTR / table technical settings / group include CONTENTS are not migrated by the native engine (the abapgit engine migrates all of them); native descriptions are written on create only. DDIC structure-editor objects (doma/dtel/ttyp) ride the abapgit engine or the package import, not this endpoint's native path.
- Same gates as package import: `read_only` deployments answer 403 `READ_ONLY` (dry_run exempt; engine=abapgit answers 409 there — classrun writes), 32 MB body cap, multi-system scoping (`/api/s/{system}/import/object/...`), `transport=` binding.

### 12. Agent runtime surface (sapcli absorption, v0.21)

Six endpoints adapted from [jfilak/sapcli](https://github.com/jfilak/sapcli) (the pyrfc author's CLI — "coding agents love `sapcli abap run`"). All ride the ADT channel: they inherit the `adt` capability switch, multi-system scoped forms (`/api/s/{system}/...`) and auth automatically. `POST /api/table/osql` and `POST /api/table/read` share the read-only posture; execution endpoints (`aunit`/`atc`) are like `/api/rfc` — SAP-side authorization is the boundary; `abap/run` and CTS writes are blocked by `read_only`.

```bash
# ① Run an ABAP snippet: temp if_oo_adt_classrun class → activate → execute → delete
curl -X POST http://127.0.0.1:3000/api/abap/run -H "Content-Type: application/json" \
  -d '{"source": "out->write( |Hello, { sy-uname }!| )."}'
# → {"ok":true,"output":"Hello, DEVELOPER!","class":"ZCL_SFA_RUN_DEVELOPER_XY","duration_ms":1820,"deleted":true}
#   Business failure = HTTP 200 + ok:false + step ("syntax_check"|"activate"|"execute") + issues/problems.
#   Package defaults to $TMP; class name is <prefix>_<user>_<random> within 30 chars.

# ② Run ABAP Unit tests (async 3-step: start → poll → fetch; or coverage=true via testruns + coverage/measurements)
curl -X POST http://127.0.0.1:3000/api/tests/aunit -H "Content-Type: application/json" \
  -d '{"objects":[{"type":"class","name":"ZCL_MINE"}],"format":"json","coverage":true,"include_statements":true}'
# → {"run_id":"…","summary":{"tests":5,"alerts":1,…},"programs":[…],"alerts":[…],
#    "coverage":{"measurement_id":"…","summary":{"statement":{"executed":…,"total":…,"percent":…},…},"objects":[…],"statements":[…]}}
#   format: "json" (parsed) | "junit4" | "raw" (result XML verbatim — CI-ready).
#   objects[].type: class|program|interface|fugr|func|package (package can't mix with others).
#   coverage=true requires format="json" and supports class|interface|program|fugr|package.

# ③ Run ATC checks (quality gate after writing code)
curl -X POST http://127.0.0.1:3000/api/atc/run -H "Content-Type: application/json" \
  -d '{"objects":[{"type":"class","name":"ZCL_MINE"}]}'
# → {"variant":"ZABAP_CLOUD_DEVELOPMENT","worklist_id":"…","objects":[{name,findings:[…]}],
#    "total_findings":3,"by_priority":{"1":3}}
#   variant omitted → read from atc/customizing (systemCheckVariant). Can take ~60s on small classes.

# ④ CTS transport requests: create / read / release / delete
curl -X POST http://127.0.0.1:3000/api/cts/requests -H "Content-Type: application/json" \
  -d '{"type":"workbench","description":"my change"}'
# → {"number":"A4HK900158","status":"D",…}
curl http://127.0.0.1:3000/api/cts/requests/A4HK900158          # + tasks & locked objects
curl -X POST http://127.0.0.1:3000/api/cts/requests/A4HK900158/release?recursive=true
# → {"released":true}   business failure stays 200 + released:false (e.g. check report errors)
curl -X DELETE http://127.0.0.1:3000/api/cts/requests/A4HK900158?recursive=true
#   ⚠️ released requests cannot be deleted (SAP refuses); type ∈ workbench|customizing|
#   transport-of-copies|development-correction|repair. Blocked on read_only.

# ⑤ Quick search across ALL object types (classes/tables/CDS/…) — complements
#    POST /api/functions/search which only finds function modules
curl 'http://127.0.0.1:3000/api/objects/search?q=BAPIRET'
# → {"objects":[{"name":"BAPIRET2","typ":"TABL/DS","package":"SBF_BAPI","uri":"/sap/bc/adt/ddic/structures/bapiret2"}]}
#    The uri feeds ANY /api/adt/{path} directly. Term auto-gets a trailing *.

# ⑥ OpenSQL SELECT via the ADT data preview — reads pooled tables & joins that
#    RFC_READ_TABLE refuses (ENLFDIR etc.), no 512-byte row cap
curl -X POST http://127.0.0.1:3000/api/table/osql -H "Content-Type: application/json" \
  -d '{"sql":"select mandt, cccategory from t000","rows":10}'
# → {"columns":[…],"rows":[{…}],"row_count":3,"total_rows":3}   (values are strings)
#    SELECT/WITH only; write operations go through BAPI/RFC/object endpoints.
```

Implementation notes worth knowing:
- **abap run executes in a fresh ADT session** (the CSRF token + cookies are forcibly refreshed before `POST oo/classrun/{name}`) — the classrun service caches class metadata per ABAP session, so running a just-activated class in the same session yields the cryptic *"Class does not implement if_oo_adt_classrun~main method!"* (sapcli dodges this with `connection.new_session()`). The temp class is deleted in a `finally` step even when execution fails or times out.
- **aunit polls with 1s short polls**, not `withLongPolling=true` (long polls can collide with the gateway's client-side HTTP timeout). Overall deadline: `timeout_secs` (default 120).
- Typical loop: write code (`POST /api/objects/...`) → `POST /api/tests/aunit` → `POST /api/atc/run` → iterate; put objects on a transport via `POST /api/cts/requests` + `objects` writes' `transport` field.

### 13. SAP-side login methods (v0.21)

Auth lives in a per-system **`auth` block** — primary channel mutually exclusive (basic / sso2 / plugin / oauth, "exactly one" enforced at load), plus an optional `snc` overlay. Passwords/tickets support `${VAR}` interpolation; the same block shape drives both the RFC connection and (via inheritance) the ADT channel.

```toml
[systems.prd]
ashost = "…"
sysnr = "00"
client = "001"

# Primary channel — pick exactly one:
[systems.prd.auth.basic]
user = "DEVELOPER"
passwd = "${SAP_PASSWD}"

# [systems.prd.auth.sso2]
# ticket = "${SAP_SSO2_TICKET}"          # SAP Logon Ticket (identity in the ticket)

# [systems.prd.auth.plugin]              # external plugin (ADT channel only)
# command = "/usr/local/bin/sap-auth-helper"   # absolute path, enforced
# params = { tenant = "a4h" }
# cache_secs = 300

# [systems.prd.auth.oauth]               # BTP/ABAP Cloud — system-level use is
# token_url = "https://…/oauth/token"    # rejected; put it under adt.auth (below)
# client_id = "sb-…"
# client_secret = "${SAP_BTP_SECRET}"

# Optional SNC overlay (combines with any primary):
[systems.prd.auth.snc]
qop = "8"
partnername = "p:CN=A4H"
lib = "gsskrb5"          # myname optional
```

The ADT channel has its own **`adt` block** — `base_url` (default `http://<ashost>:50000`, `""` = disabled), `tls` (mTLS: `cert`/`key`/`ca`; encrypted private keys rejected with a fix hint), and `auth` **override** (absent = inherit the system auth; present = replace whole):

```toml
[systems.prd.adt]
base_url = "https://host:44300"

[systems.prd.adt.tls]
cert = "/etc/sap/client.pem"    # key optional (combined PEM); ca optional

# Override example — production ADT on a separate account:
[systems.prd.adt.auth.basic]
user = "adt_account"
passwd = "${SAP_PRD_ADT_PASSWD}"

# BTP/ABAP Cloud (Basic is rejected there; RFC does not exist on BTP —
# an oauth system serves /api/adt/** only):
[systems.btp.adt.auth.oauth]
token_url = "https://acme.authentication.eu10.hana.ondemand.com/oauth/token"
client_id = "sb-…"
client_secret = "${SAP_BTP_SECRET}"
# grant = "authorization_code"            # optional (default client_credentials);
# user = "you@example.com"                # optional — set BOTH to use the password grant
# passwd = "${SAP_BTP_PASSWD}"
```

**BTP trial / `binding-secret` bindings (v0.23)**: the broker client only allows `client_credentials`, but a trial ABAP system **rejects** those tokens (no user identity → 401 "Anmeldung fehlgeschlagen"). Two working paths, pick one:

- **Password grant** (simplest — sapcli's way): if the XSUAA client allows the password grant, add `user` + `passwd` (your BTP login) to the oauth block — the gateway fetches user-backed tokens directly, refresh token reused automatically. Probe your client first: a dummy password returning *"User authentication failed"* (not *"unauthorized_client"*) means the grant is enabled.
- **Browser authorization** (works everywhere): set `grant = "authorization_code"`, then run the flow once:
  ```bash
  # 1) Start the flow → get the authorize URL
  curl -X POST http://127.0.0.1:3000/api/setup/system/btp/authorize
  #    → 202 {"authorize_url": "https://<tenant>.authentication.../oauth/authorize?…",
  #           "redirect_uri": "http://localhost:3000/oauth/callback", "state": "…", "expires_in_secs": 600}
  # 2) Open authorize_url in the browser, log in with the BTP user — the callback
  #    lands on the local gateway and the refresh token is stored + hot-injected.
  #    Gateway on a remote host (callback unreachable)? Copy the ?code= from the
  #    browser address bar and finish manually:
  curl -X POST http://127.0.0.1:3000/api/setup/system/btp/authorize \
    -H "Content-Type: application/json" -d '{"code":"<paste>"}'
  # 3) GET /api/setup/system/btp → "oauth": {"grant":"authorization_code","authorized":true,"user":"…"}
  ```
  - The refresh token lives in `sap_oauth_state.json` (`SAP_OAUTH_STATE_FILE`, 0600) and survives restarts; the setup console shows an **Authorize** button for such systems.
  - Refresh failure is **fail-fast** (`ADT_OAUTH_REAUTH`) — the gateway never falls back to a user-less `client_credentials` token the ABAP system would reject; just re-run the authorize flow.
  - Redirect default is `http://localhost:<port>/oauth/callback` (XSUAA without `redirect-uris` only allows `localhost`), so **the browser must run on the gateway host**; `redirect_uri` override available on the authorize call.

**ADT-only systems (v0.23)**: a system with **no RFC coordinates** (`ashost`/`conn` absent) and an `adt` block with `base_url` + `auth` is an ADT-only system — the BTP/ABAP Cloud shape. No placeholder system-level `auth` needed:

```toml
[systems.btp]
# no ashost / sysnr / conn — RFC does not exist on BTP

[systems.btp.adt]
base_url = "https://1bc3fa3b-….abap.ap21.hana.ondemand.com"

[systems.btp.adt.auth.oauth]
token_url = "https://<tenant>.authentication.ap21.hana.ondemand.com/oauth/token"
client_id = "sb-…"
client_secret = "${SAP_BTP_SECRET}"
grant = "authorization_code"        # then run the authorize flow once (above)
```

- `/api/systems` reports `auth: "adt-only"`; the readiness probe (`/ready`, the console Test button, the 60s probe loop) pings **ADT** (light discovery GET) instead of `RFC_PING` — the card shows real health, not a permanent "unreachable".
- RFC-side calls (`/api/rfc`, `/api/functions/**`, `/api/table/**`, …) are rejected at the entry with **400 `RFC_NOT_AVAILABLE`** instead of timing out against a nonexistent RFC port. The system's API surface is `/api/s/{name}/adt/**` (same shapes as `/api/adt/**`) plus the `/api/s/{name}/dumps/**`, `/api/s/{name}/tests/**`, `/api/s/{name}/atc/**` ADT-derived endpoints.

Notes:
- `GET /api/systems` reports each system's `auth`: `basic` | `sso2` | `plugin` | `oauth` (+`+snc`).
- `conn` passthrough **rejects auth keys** (`USER`/`PASSWD`/`MYSAPSSO2`/`SNC_*`) at load — auth only comes from the auth block (no dual representation).
- OAuth token cache + refresh-token reuse is in-memory; 401 → one forced re-grant. Plugin responses cache for `cache_secs`; 401 → invalidate and re-run once.
- The `.env` single-system path is unchanged (`SAP_USER`/`SAP_PASSWD` map to basic; `SAP_ADT_USER`/`SAP_ADT_PASSWD` override only when different).
- Startup hygiene: world-readable config with plaintext credentials (non-`${VAR}` values under auth) logs a WARN suggesting `chmod 600` / `${VAR}` form.
- ⚠️ **Config breaking change (v0.21)**: flat `user`/`passwd`/`mysapsso2`/`snc_*`/`adt_user`/`adt_passwd`/`adt_cert`… fields are gone — migrate to `auth.*` / `adt.*` blocks (structure above).

### 14. ABAP debugger (v0.22): breakpoints / step / variables

Remote ABAP debugging through the gateway's own stateful ADT channel — no Eclipse needed. The debugger surface ports the ADT contract proven end-to-end by [oisee/vibing-steampunk](https://github.com/oisee/vibing-steampunk) (MIT; contract notes in `docs/DEBUGGER-CONTRACT.zh-CN.md`). Workflow: **set breakpoint → start session (listen) → trigger same-user code → poll → inspect → step/resume → close**.

| Goal | Endpoint |
|------|----------|
| Set breakpoints (no session needed; whole-set replace) | `POST /api/debug/breakpoints` |
| List breakpoints | `GET /api/debug/breakpoints` |
| Delete one / clear all | `DELETE /api/debug/breakpoints/{id}` · `DELETE /api/debug/breakpoints?all=true` |
| Start session (listen runs server-side; agent polls) | `POST /api/debug/sessions` |
| Poll status | `GET /api/debug/sessions/{sid}` |
| Call stack | `GET /api/debug/sessions/{sid}/stack` |
| Variables (auto-descends `@ROOT`→`@LOCALS`; `?parent=ID` expands structures/tables; `?frame=N` reads caller-frame locals) | `GET /api/debug/sessions/{sid}/variables` |
| **Write variable** (read_only systems: 403) | `PUT /api/debug/sessions/{sid}/variables/{name}` |
| Step / resume (`step_into`/`step_over`/`step_out`/`resume`) | `POST /api/debug/sessions/{sid}/control` |
| Close (detach + remove listener + clear breakpoints) | `DELETE /api/debug/sessions/{sid}` |

```bash
# 1) Breakpoint first — targets: kind=prog/class/fm (+group) or kind=uri; names are
#    lowercased automatically (the breakpoint URI-mapper is case-sensitive)
curl -X POST http://127.0.0.1:3000/api/debug/breakpoints -H "Content-Type: application/json" \
  -d '{"targets":[{"kind":"class","name":"ZCL_MINE","line":42}]}'

# 2) Session: server blocks on the ADT listener (listen_secs is also the debuggee's
#    wait window); agent polls GET /api/debug/sessions/{sid}
curl -X POST http://127.0.0.1:3000/api/debug/sessions -H "Content-Type: application/json" \
  -d '{"listen_secs":60}'
# → 202 {"sid":"dbg-…","state":"listening"}

# 3) Trigger the same user's code (gateway user = breakpoint owner) ~1s AFTER
#    session create (the listener needs a beat to register server-side; a debuggee
#    hitting the breakpoint before registration is simply skipped):
#    /api/abap/run (fresh session — ideal) or /api/rfc

# 4) Poll → state "stopped" → stack / variables → step/resume → close
curl http://127.0.0.1:3000/api/debug/sessions/{sid}            # {"state":"stopped","position":{...}}
curl http://127.0.0.1:3000/api/debug/sessions/{sid}/stack
curl http://127.0.0.1:3000/api/debug/sessions/{sid}/variables   # LV_X=1 → PUT 99 → step_over → 100
curl -X PUT http://127.0.0.1:3000/api/debug/sessions/{sid}/variables/LV_X \
  -H "Content-Type: application/json" -d '{"value":"99"}'
curl -X POST http://127.0.0.1:3000/api/debug/sessions/{sid}/control \
  -H "Content-Type: application/json" -d '{"action":"step_over"}'   # or "resume"
curl -X DELETE http://127.0.0.1:3000/api/debug/sessions/{sid}
```

Key behaviors (all verified on A4H/816, see `docs/DEBUGGER-CONTRACT.zh-CN.md`):

- **Debugger and debuggee are separate sessions** — triggering via `/api/abap/run` is ideal (it forces a fresh session). Polling reads in-memory state: zero SAP round trips.
- **`DELETE /api/debug/sessions/{sid}` ends external debugging for the gateway user and wipes ALL of the user's external breakpoints** — that is SAP semantics, not a choice. It is also the cleanup lever: a stale listener or breakpoints can be cleared with `DELETE /api/debug/breakpoints?all=true` or by closing the session.
- **An external breakpoint with no listening session is skipped, never hangs** the trigger. A stopped debuggee waits ≈ `listen_secs`, then continues on its own.
- **One session per system** (debugging holds a work process): second `POST` → `409 DEBUG_SESSION_EXISTS`. Session idle > 30 min is torn down automatically.
- **resume ends with `ended: true`** (`debuggeeEnded`) — that is the normal terminal state, not an error.
- **read_only grading**: observe (listen/stack/variables read/step/watchpoints) works on read-only systems; only variable writes get `403 READ_ONLY`. Watchpoints are a session-scoped observation surface that stores nothing — REST and MCP `watchpoint_manage` share the rule.
- `system_debug: true` (bp_set body flag — NOT a session flag) arms breakpoints in SAP standard code (without it they are accepted but never fire). Line targets without a statement come back in `rejected[]` with SAP's reason.
- **Graceful shutdown cleans up**: on SIGTERM/drain the gateway tears down every debug session (detach + listener removal + breakpoint wipe) within ~20s before exiting — a stale listener row would silently swallow the user's next debuggee.
- Capability flag: `GET /api/version` → `capabilities.debug`. Multi-system scope applies (`/api/s/{system}/debug/**`); the scoped `DELETE …/sessions/{sid}` still verifies sid ownership.
- MCP mirrors ship as `debug_manage` + `debug_inspect` (`tools/list`).

### 15. Code navigation, version history & formatting (ADT read-only surface)

Read-only ADT verbs for exploring large codebases without pulling entire files, inspecting historical changes, and formatting ABAP source. All endpoints are allowed on `read_only` deployments and support multi-system scoping (`/api/s/{system}/...`):

```bash
# ① All-object where-used (2-step ADT usageReferences; works for class/intf/prog/tabl/stru/cds/func/…)
curl 'http://127.0.0.1:3000/api/objects/stru/BAPIRET2/where-used?max=50'

# ② Structural outline (nested methods/types/attributes + def/impl line ranges)
curl 'http://127.0.0.1:3000/api/objects/class/CX_SY_ZERODIVIDE/outline?version=active'

# ③ Class / interface inheritance hierarchy (direction=both|supertypes|subtypes)
curl 'http://127.0.0.1:3000/api/objects/class/CX_SY_ARITHMETIC_ERROR/hierarchy?direction=both'

# ④ Source version history: list versions, then read one historical version by id
#    (for classes, optional ?include=main|definitions|implementations|testclasses|macros)
curl 'http://127.0.0.1:3000/api/objects/class/CL_RUNTIME_ERROR/versions'
curl 'http://127.0.0.1:3000/api/objects/class/CL_RUNTIME_ERROR/versions/00000'

# ⑤ SAP Pretty-Printer (formats inline without modifying any object)
curl -X POST http://127.0.0.1:3000/api/abap/format -H "Content-Type: application/json" \
  -d '{"source":"report ztest.\ndata lv_x type i."}'
# → {"source":"REPORT ztest.\nDATA lv_x TYPE i.","changed":true}

# ⑥ Object context packer: target source + stripped Public API of its dependencies
curl 'http://127.0.0.1:3000/api/objects/class/ZCL_MINE/context?max_deps=12&include_standard=false'

# ⑦ Cross-object / package source grep (pure ADT — works on both on-prem & BTP)
curl -X POST http://127.0.0.1:3000/api/objects/grep -H "Content-Type: application/json" \
  -d '{"package":"SABP_REGEX","pattern":"create_pcre","max_objects":50,"context_lines":1}'

# ⑧ Stateless batch activation (write cross-dependent objects with activate:false, then activate together)
curl -X POST http://127.0.0.1:3000/api/objects/activate -H "Content-Type: application/json" \
  -d '{"objects":[{"type":"intf","name":"ZIF_FOO"},{"type":"class","name":"ZCL_FOO"}]}'

# ⑨ CTS list & description update (complements §12 create/read/release/delete)
curl 'http://127.0.0.1:3000/api/cts/requests?status=D&max=20'
curl -X PUT http://127.0.0.1:3000/api/cts/requests/A4HK900158 -H "Content-Type: application/json" \
  -d '{"description":"updated title"}'
```

- MCP mirrors ship as `navigate_object` (`action`: `where_used`/`outline`/`hierarchy`/`context`/`versions`/`version_source`), `batch_activate`, and `format_abap`.
- §12's endpoints mirror to MCP as well (the write→test→quality→transport loop for MCP-only clients): `run_abap`, `run_aunit` (always parsed JSON — junit4/raw are REST-only), `run_atc`, `cts_manage` (`action`: create/list/get/update/release/delete; write actions honor `read_only`), plus exploration tools `objects_search`, `grep_source`, `read_table_osql`.
- Read-only rules: `where-used`/`outline`/`hierarchy`/`context`/`versions`/`grep`/`format` and `GET /api/cts/requests` are allowed on `read_only` deployments; validate-before-create `POST /api/objects/validate` and delete pre-check `POST /api/objects/delete-check` are read-semantic POSTs (ADT validation resources, zero writes) and allowed too; `POST /api/objects/activate`, `PUT /api/cts/requests/{tr}` and `POST /api/quickfixes/apply` return `403 READ_ONLY`.

### 16. abapGit repos (git ⇄ SAP sync via the persistent bridge)

The gateway carries an **SAP-side abapGit bridge** (local package `$SFA_BRIDGE`, RFC FM `Z_SFA_BRIDGE`): a thin RFC wrapper around the system's installed abapGit. Repos surface = six endpoints, each one ordinary RFC call ("one request, one RFC" — no temp objects, no extra ADT sessions). Multi-system scope `/api/s/{system}/repos/**` applies; MCP mirrors `repo_manage` (list/add/status/delete) + `repo_sync` (pull/push).

```bash
# 0) Plugin face — the bridge auto-installs on first use; explicit fallback:
GET  /api/plugins                                   # manifest + SAP-side state (installed/version/up_to_date)
POST /api/plugins/abapgit/install                   # idempotent; version mismatch = upgrade in place
POST /api/repos/install-bridge                      # same thing, repos-face alias (admin gate)
DELETE /api/plugins/abapgit?purge_bridge=true       # explicit opt-in to delete SAP-side bridge objects

# 1) List repos (all systems' abapGit repos; metadata: url/branch/offline/dot)
curl http://127.0.0.1:3000/api/repos

# 2) Register an online repo (branch resolution runs at registration; private repos need auth)
curl -X POST http://127.0.0.1:3000/api/repos -H "Content-Type: application/json" \
  -d '{"url":"https://github.com/me/repo.git","package":"$MYREPO",
       "auth":{"type":"basic","user":"me","password":"ghp_xxx"}}'
# → 200 {"ok":true,"key":"…","package":"$MYREPO","url":"…"}
# Same package already has a repo → 409 PACKAGE_OCCUPIED; URL already installed → 409 REPO_URL_EXISTS

# 3) Status: match=false rows + counts (default) or ?all=true full matrix (2000-row cap, truncated flag)
curl 'http://127.0.0.1:3000/api/repos/$MYREPO?all=true'
# → {"ok":true,"package":"$MYREPO","rows":[{obj_type,obj_name,path,filename,match,lstate,rstate,inactive,packmove}],
#     "counts":{total,changed,added,deleted,inactive,emitted},"truncated":false}

# 4) Pull = refresh + deserialize whole remote (GUI Pull semantics; = import mode=pull thin alias)
curl -X POST http://127.0.0.1:3000/api/repos/$MYREPO/pull -H "Content-Type: application/json" \
  -d '{"auth":{"type":"basic","user":"me","password":"ghp_xxx"}}'
# → {"ok":true,"mode":"pull","package":"$MYREPO","url":"…","log":[…],"log_status":…}

# 5) Push: stage "changed" (default, stage_logic) or explicit file list; NEVER force
curl -X POST http://127.0.0.1:3000/api/repos/$MYREPO/push -H "Content-Type: application/json" \
  -d '{"message":"agent edit: ZCL_FOO","author":{"name":"agent","email":"agent@example.com"},
       "auth":{"type":"basic","user":"me","password":"ghp_xxx"}}'
# → {"ok":true,"package":"$MYREPO","url":"…","branch":"main","staged":3}
# Content-level conflict guard: staging a file whose status row has rstate (the remote
# changed it since the last sync) refuses with 409 PUSH_CONFLICT ("pull first, then push")
# — the commit is always built on the real remote HEAD (never force), so without this
# guard your staged version would silently overwrite someone else's remote edit to the
# same file. Pull, then push.

# 6) Delete = DEREGISTER ONLY (persists: repo/repo_cs/repo_data rows + favorite; objects untouched)
curl -X DELETE http://127.0.0.1:3000/api/repos/$MYREPO
# → {"ok":true,"package":"$MYREPO","objects_in_package":12,"semantics":"repo deregistered only; objects in the package are untouched"}
# objects_in_package>0 → residue visible; delete package objects yourself if you want a clean slate
```

Credentials discipline: the `auth` block travels **per call** and is injected into the SAP session's in-memory login table for exactly that call, then cleared — never persisted on SAP or gateway, never logged. Push **requires** auth (git push always authenticates; public repos too → missing auth = `401 REPO_AUTH_MISSING`); pull of a public repo needs none. Push author: body `author{name,email}` → `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` env; missing either → `400 PUSH_NO_AUTHOR`.

Grading: `read_only` systems allow the GET face (list/status; if the bridge isn't installed they answer `503 BRIDGE_NOT_INSTALLED` — auto-install is a write) plus the two read-semantic POSTs of the bridge-free ADT face (`POST /api/repos/external-info` pre-registration check, `POST /api/repos/{pkg}/check` pull simulation — both zero-write), and block everything else (register/pull/push/branch switch/bridge install/unregister) with `403 READ_ONLY`. `SAP_MODE=runtime` unmounts the whole face. `SAP_ABAPGIT_PLUGIN=off` → `503 PLUGIN_DISABLED` on the whole face (core `engine=abapgit` export/import is NOT affected — that's gateway capability, not the plugin face).

Bridge facts: `/api/systems` cards carry `abapgit` (repo installed) + `abapgit_version` + `bridge` (bridge version — stale triggers auto-upgrade on next write op; failed upgrade = `503 BRIDGE_VERSION_STALE` with the install hint). Bridge errors keep upstream text verbatim (`BRIDGE_ERROR` 500). git network ops default to a 120s timeout (`timeout_secs` in the body overrides).

Cloud-flavor note (ABAP Cloud / BTP trial / steampunk-style SCs): register repos onto **`$` local packages** and pass `"abap_lang_vers":"cloudDevelopment"` (or pull `lang_version`) when the repo's dot doesn't match the package's language version — deserialization otherwise refuses standard-language code in cloud SCs.

### Thin plugins (ecosystem layer)

Beyond the built-in `abapgit` rich plugin, the gateway discovers **thin plugins** — pure data packages under `plugins/<name>/` (`plugin.json` manifest + SAP-side ABAP bridge + Markdown doc, **zero Rust**), hot-scanned at startup and on every `POST /api/admin/reload`. Manifest is **data, never executed**; third-party declarations are treated as untrusted. Full ABI spec: [CONTRIBUTING-PLUGINS.md](./CONTRIBUTING-PLUGINS.md); curated list: [docs/PLUGINS.md](./docs/PLUGINS.md); reference implementation: `plugins/demo-echo/` (zero-dep echo/bridge_info/sysinfo).

```bash
# List (built-in + thin, with ops/write flags/MCP tool names/trust annotation)
curl http://127.0.0.1:3000/api/plugins

# Install a thin plugin: zip upload (≤8MB) or URL (github git_url → codeload zip;
# zip-slip protected). Admin write gate applies.
curl -X POST http://127.0.0.1:3000/api/plugins/install \
  -H "Content-Type: application/zip" --data-binary @my-plugin.zip
curl -X POST http://127.0.0.1:3000/api/plugins/install -H "Content-Type: application/json" \
  -d '{"git_url":"https://github.com/you/my-plugin","ref":"main"}'

# Read its doc (Markdown, verbatim)
curl http://127.0.0.1:3000/api/plugins/demo-echo/doc

# Call an op — generic dispatcher through the plugin's OWN bridge FM
# (same IV_OP/IV_PAYLOAD → EV_RESULT/EV_CODE wire protocol as the built-in bridge)
curl -X POST http://127.0.0.1:3000/api/plugins/demo-echo/call \
  -H "Content-Type: application/json" -d '{"op":"echo","payload":{"hello":"world"}}'
# → {"ok":true,"echo":{"hello":"world"},"plugin":"demo-echo","op":"echo",
#    "plugin_source":"thin (page-declared-untrusted)"}
# body: {op, payload?, auth?, timeout_secs?} — auth = per-call credentials,
# injected into the bridge's session-memory login table, cleared after the call,
# never persisted. write:true ops auto-install/upgrade the bridge on first call;
# read ops answer 503 BRIDGE_NOT_INSTALLED instead (install is a write).

# Uninstall = directory deactivation guidance; deleting SAP-side bridge objects
# is explicit opt-in (those are objects in YOUR system)
curl -X DELETE http://127.0.0.1:3000/api/plugins/demo-echo?purge_bridge=true
```

- **read_only grading is per-op**: ops declared `write:true` in the manifest are blocked with `403 READ_ONLY` on read-only systems; read ops keep working. `write` calls never retry (no double execution on lost responses).
- **MCP mirrors**: every op becomes a tool — single-op plugins expose bare `{mcp_tool}`, multi-op ones `{mcp_tool}_{op}` (e.g. `demo_echo_echo`); tool descriptions carry the untrusted-declaration notice; `tools/list` recomputes on each listing, so hot rescans take effect immediately.
- Gates: `SAP_ABAPGIT_PLUGIN=off` → `503 PLUGIN_DISABLED` on the whole plugin face; `SAP_MODE=runtime` never mounts it; installation (and bridge auto-install) go through the config-write gate (`admin_write_gate`).

## Key constraints (pitfalls to avoid)

1. **Parameter names must be uppercase**: SAP parameter names are case-sensitive; in JSON always use uppercase (e.g. `USERNAME`, not `username`).
2. **Inspect the interface before invoking**: don't guess parameter names/types — confirm them with endpoint 2 first.
3. **Pass strings for CHAR, numbers for INT**: `{"REQUTEXT":"hi"}`, `{"MAX_ROWS":100}`.
4. **Use explicit type markers for BCD/INT8/binary**: `{"type":"BCD","value":"123.45"}`, `{"type":"BYTES","value":"<base64>"}`.
5. **Commit transactions explicitly for BAPIs**: after a write BAPI (CREATE/UPDATE/DELETE) succeeds, you must call `BAPI_TRANSACTION_COMMIT`, otherwise the changes do not take effect.
6. **Check RETURN for errors**: BAPIs usually do not raise HTTP errors; instead they return rows with `TYPE=E` (error) in the `RETURN` table. `read_return: true` brings it out automatically.
7. **HTTP status codes are semantic**: 4xx (400/401/403/404/405/429) are mostly caller-side problems; 5xx (500/502/504) are mostly SAP system or network problems. The response body's `error.code` = HTTP status code, `error.key` = machine code (e.g. `FU_NOT_FOUND` / `AUTH_INVALID` / `RATE_LIMITED`); branch precisely on both.
8. **Transparent table queries are limited**: endpoints 4/5 are generally available for DDIC structures; transparent tables (e.g. MARA) may return `NOT_FOUND` depending on system configuration.
9. **Calls have timeouts**: a single SAP call times out after 60s by default (configurable via `SAP_REQUEST_TIMEOUT_SECS`); timeout returns `504`. `/api/rfc` accepts a per-request `timeout_secs` in the body to override it (relax it for slow endpoints like batch BAPIs or large table queries).
10. **Rate limiting**: when `SAP_RATE_LIMIT_RPS` is set, `/api` is rate-limited per caller IP; exceeding the limit returns `429` (`key=RATE_LIMITED`). No rate limit by default.
11. **Source endpoints fall back to ADT automatically**: `/api/functions/{name}/source` and `/api/programs/{name}/source` try the RFC path (`RPY_FUNCTIONMODULE_READ` / `RPY_PROGRAM_READ`) first; on failure (except NOT_FOUND) they re-read via ADT. The response's `source_via` field says which channel served it (`rfc` / `adt`). This matters because sources with lines wider than 72 chars (common in modern ABAP) fail the RPY path on some systems.
12. **Activation failure is not an HTTP error**: write endpoints return 200 with `activated.success=false` + `problems[]` when SAP refuses to activate — always check `activated` in the response body. Table/structure writes additionally **cross-check activation against the full inactive-objects list** (`GET /sap/bc/adt/activation/inactiveobjects`) after SAP reports success: SAP can answer an activation with 200 and no messages while leaving only the inactive version in DD02L (observed on append structures) — such a false success is downgraded to `activated.success=false` with a problem line. If the list itself can't be read (older releases without the endpoint), the result stays as reported and a warning notes the unverified activation.
13. **FM signature lives in the source (SEDI form)**: modern ADT systems store a function module's parameter signature **inline in the FUNCTION statement** — `FUNCTION zfm IMPORTING VALUE(iv) TYPE i EXPORTING VALUE(ev) TYPE i.` — and **reject** the classic `*" IMPORTING ...` comment block (400 "Parameter comment blocks are not allowed"). The gateway converts classic blocks automatically on write, and the RFC read endpoint (`/api/functions/{n}/source`) still shows the classic form — prefer `GET /api/objects/func/{n}/source` (ADT form) when doing read-modify-write. Signature changes **do** register in the FM interface — **except** for modules that are (or ever were) `rfc_enabled`: those keep a frozen interface (SAP ignores source-level signature changes); delete + recreate to change them. After such a change, interface reads are immediately fresh, and since v0.18.1 **invoking** works immediately too — the write hook drops the SDK's stale descriptor entry. Only a signature changed outside the gateway (SE37) can leave the SDK stale until `POST /api/admin/reload` — the `409 SIGNATURE_STALE` (flat port) or the `/api/rfc` parameter error will point there; no process restart is ever required for signature changes.

## Typical task example

**Task: list users in the SAP system**

```bash
# 1. Search for the relevant function
curl -X POST http://127.0.0.1:3000/api/functions/search \
  -H "Content-Type: application/json" \
  -d '{"pattern":"BAPI_USER_GETLIST"}'
# → Confirm BAPI_USER_GETLIST exists

# 2. Inspect the interface; see what the return table is called and its fields
curl http://127.0.0.1:3000/api/functions/BAPI_USER_GETLIST
# → Find the EXPORT table USERLIST, with fields like USERNAME

# 3. Invoke, reading the USERLIST table
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{
    "func_name": "BAPI_USER_GETLIST",
    "table_outputs": {"USERLIST": [{"name": "USERNAME", "max_len": 12}, {"name": "FULLNAME", "max_len": 50}]},
    "read_return": true
  }'
```

## Health checks

The two probes have different semantics:

- `GET /health` — liveness, **does not touch SAP**, returns `{"status":"ok","version":"..."}` instantly; indicates whether the process is alive (version included as a freebie for pollers).
- `GET /ready` — readiness, uses the connection pool to call `RFC_PING` (5s timeout) to verify SAP reachability; on success `{"status":"ready","sap":"ok"}`, on failure/timeout returns `503`.
- `GET /metrics` — Prometheus metrics (unauthenticated): connection pool idle/total/max, RFC call counts/latency. For scraping by collection systems.

```bash
curl http://127.0.0.1:3000/health
# → {"status":"ok","version":"0.10.0"}   (does not touch SAP; liveness only)

curl http://127.0.0.1:3000/ready
# → {"status":"ready","sap":"ok"}   (connects to SAP and runs RFC_PING; returns 503 on failure)
```

## Version & capabilities (self-description)

`GET /api/version` (public, never fails on SAP outage) — call it **at the start of a session** instead of discovering deployment switches by trial-and-error 401/403/503/429:

```bash
curl http://127.0.0.1:3000/api/version
# → {
#   "name": "sap-for-agents",
#   "version": "0.10.0",
#   "commit": "0fa6d6b",                # git short hash of the build; "-dirty" = uncommitted changes
#   "capabilities": {
#     "mode": "full",                  # full = agent workbench; runtime = consumer runtime (SAP_MODE=runtime: only registry reads + /api/invokes)
#     "auth": false,                     # true = /api/* needs Bearer token (this endpoint excepted)
#     "read_only": false,                # true = write endpoints return 403 READ_ONLY
#     "adt": true,                       # true = /api/adt/** and /api/dumps* are usable
#     "debug": true,                     # true = /api/debug/** (breakpoints/step/variables) usable
#     "registry": true,                  # true = /api/registry** (cross-session API memory) is usable
#     "rate_limit_rps": null             # per-IP cap; null = unlimited
#   },
#   "latest": {                          # background GitHub release check (startup + every 24h);
#     "version": "0.11.0",               # null = not fetched / disabled (SAP_UPDATE_CHECK=off) /
#     "url": "https://github.com/...",   # unreachable — this field never blocks the response
#     "update_available": true
#   },
#   "sap": {                             # fetched lazily on first call, cached for the process lifetime
#     "sysid": "A4H", "release": "816", "host": "vhcala4h", "os": "Linux",
#     "destination": "vhcala4hci_A4H_00", "client": "001"
#   }
# }
```

- When SAP is unreachable, `sap` is `null` and `sap_error` carries the reason — the endpoint still returns 200. Same resilience for `latest` (background, cached).
- `sap.release` is the kernel/Basis level (e.g. `816`); it does **not** distinguish ECC vs S/4HANA. To detect S/4, check the `CVERS` table for the `S4CORE` component via `POST /api/table/read`.
- MCP clients get the same payload from the `get_gateway_info` tool.

## Found an anomaly? File an issue (you + your agent, together)

Your AI agent is usually the **first to notice** something is off — an empty
result that shouldn't be, a misleading error code, a silently degraded
capability. Turn that observation into a GitHub issue — **with a reproducible
scenario and without any sensitive data**. Full guide: [docs/ISSUE-GUIDE.md](./docs/ISSUE-GUIDE.md)
(Chinese: [docs/ISSUE-GUIDE.zh-CN.md](./docs/ISSUE-GUIDE.zh-CN.md)).

**The agent's duty** (what to do when you hit something suspicious):

1. **Reproduce it deterministically** — run the same request twice; a one-off
   is not an issue (network blips happen).
2. **Rule out the known self-heal first**: stale signature/behavior →
   `POST /api/admin/reload` (and check `GET /api/systems` for
   `quarantined`/`needs_reauth`).
3. **Collect the evidence block**: `GET /api/version` (gateway version +
   commit), `GET /api/systems` (SAP release / platform / capabilities), then
   the failing request and its full response.
4. **Redact** (mandatory, see below) — and tell the human exactly what you replaced.
5. **Draft the issue body** in the report structure below and ask the human to
   review & file. File with `gh issue create` **only when the human explicitly
   authorizes it** — submitting is an outward-facing action.

**Redaction rules — never leave the machine:**

- passwords, API keys, Bearer tokens, SSO2 tickets, OAuth secrets — not even fragments;
- internal hostnames / IPs / sysids → `<ashost>` / `<sysid>` placeholders;
- usernames (they are employee identifiers) → `<user>`;
- business data (table rows, customer numbers, proprietary code bodies) → truncate with `<redacted: n rows>` or rename the object.

**Safe and essential — always keep:** endpoint paths, gateway error `key`s,
HTTP status codes, SAP release numbers, parameter names, SAP-delivered object
names (e.g. `BAPI_TRANSACTION_COMMIT`), and your request/response JSON after
redaction. Note: `GET /api/adt/**` passes SAP's XML through **verbatim** — it
can embed internal URLs; scan before pasting.

```bash
# Evidence block to paste into the issue (after redaction)
curl http://127.0.0.1:3000/api/version
curl http://127.0.0.1:3000/api/systems
# then the minimal failing repro: request + verbatim response
```
