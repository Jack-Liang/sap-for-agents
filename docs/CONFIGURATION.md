# Configuration Reference

Full field reference for every environment variable the gateway reads, plus the two guided-configuration flows (agent-guided setup and multi-system `sap_systems.toml`). For a 60-second minimal setup see the README [Quick Start](../README.md#quick-start).

All configuration goes through environment variables, written to `.env` in the project root (gitignored, never committed).

## Connection variables

| Variable | Required | Default | Description |
|---|:---:|---|---|
| `SAP_ASHOST` | ✅* | — | SAP application server hostname/IP |
| `SAP_SYSNR` | ✅* | — | System number, e.g. `00` |
| `SAP_CLIENT` | ✅* | — | Client number, e.g. `001` |
| `SAP_USER` | ✅* | — | Logon account |
| `SAP_PASSWD` | ✅* | — | Logon password |

> \* The five connection vars are **all-or-nothing**: all set → single system (or `.env` globals when `sap_systems.toml` exists); **none** set and no `sap_systems.toml` → the gateway still starts in **unconfigured mode** (business endpoints answer `503 SYSTEM_NOT_CONFIGURED`) and can be configured through the [guided setup](#guided-setup-v017) API. A partially filled set is still a startup error.

## Gateway variables

| Variable | Required | Default | Description |
|---|:---:|---|---|
| `SAP_LANG` | ❌ | `EN` | Logon language (also sets the default language for doc endpoints) |
| `SAP_LISTEN_ADDR` | ❌ | `127.0.0.1:3000` | HTTP service listen address |
| `SAP_POOL_SIZE` | ❌ | `8` | SAP connection pool cap (number of concurrent calls), ≥1 |
| `SAP_POOL_IDLE_VALIDATE_SECS` | ❌ | `30` | Idle-validate threshold in seconds: connections idle longer than this are `RFC_PING`-validated (zombie connections discarded and rebuilt) before being handed out, so the first requests after an idle period no longer hit `RFC_INVALID_HANDLE`. `0` disables validation. Background: connection death has nothing to do with SAP restarts — gateway idle-disconnect policies (`gw/conn_disconnect`, system-dependent), laptop sleep/wake, Docker/VM pause+resume, VPN reconnects and firewall/NAT idle timeouts all create **silent** half-open connections; the pool never gets notified |
| `SAP_READ_ONLY` | ❌ | _(off)_ | Read-only mode (`1`/`true`/`yes`/`on`): the **SAP object plane goes deny-by-default** — everything except GET/HEAD under `/api/adt`, `/api/objects`, `/api/import`, `/api/cts` and `/api/abap/run` returns `403 READ_ONLY` (unknown POST actions included — fail-closed), plus debug variable writes. Explicitly read-only actions stay open: objects `syntax`/`grep`, `abap/format`, aunit/atc/osql/table-read, and the debug observe face (breakpoints/stack/stepping). The config plane (`/api/setup`, `/api/settings`, `/api/registry`, `/api/admin/**`) and SAP execution (`/api/rfc`, `/api/invokes`, `/mcp`) are **not** covered by this switch — gateway config has its own admin gate, and SAP-side authorizations remain the execution boundary. Runtime-switchable via `PUT /api/settings` |
| `SAP_REQUEST_TIMEOUT_SECS` | ❌ | `60` | Global timeout in seconds for a single SAP call, ≥1; returns 504 on timeout. `/api/rfc` accepts a per-request `timeout_secs` in the body to override it |
| `SAP_MODE` | ❌ | `full` | Runtime profile (`runtime`): shrinks the gateway to a pure consumer runtime — only `GET /api/registry`, `POST /api/invokes/{alias}` and public pages/probes stay; everything else under `/api/*` and `/mcp` returns `403 RUNTIME_MODE` (see `/api/version` → `capabilities.mode`). Default `full` = the agent workbench |
| `SAP_REGISTRY_FILE` | ❌ | `./registry.json` | API registry file (v0.12, cross-session memory for agents): every remote-enabled FM successfully written through the gateway is auto-registered as a `draft` entry (`GET /api/registry`); deleting the FM tombstones its entry. Local JSON, survives restarts, independent of SAP; a corrupt file is backed up (`.corrupt-<ts>`) and the gateway starts with an empty registry |
| `SAP_RATE_LIMIT_RPS` | ❌ | _(no rate limit)_ | Requests per second per caller IP for `/api`; set ≥1 to enable; returns 429 when exceeded |
| `SAP_UPDATE_CHECK` | ❌ | _(on)_ | New-release check: at startup and every 24h the gateway makes one anonymous GET to `api.github.com` for this repo's latest release (no telemetry, no user data). Result surfaces in `/api/version` → `latest` and the web UI footer. Set `off`/`false`/`0`/`no` to disable (fully offline) |
| `SAP_ROLE` | ❌ | `client` | Run mode: `client`/`server`/`both` (server mode: see [SERVER_MODE.md](./SERVER_MODE.md)) |
| `SAP_SDK_DIR` | ❌ | `./nwrfcsdk` | SDK root directory (for Docker/CI/custom paths) |
| `SAP_SYSTEMS_FILE` | ❌ | `./sap_systems.toml` | Multi-system config file (v0.16). Absent → single system synthesized from the `SAP_*` vars above (behavior identical to previous versions). Present → the set of systems is defined entirely by this file (the `SAP_ASHOST` family in `.env` is ignored; a startup log line notes this). See [Multiple systems](#multiple-systems-v016) below |
| `SAP_SETUP` | ❌ | _(on)_ | Guided-setup switch (v0.17): `off`/`false`/`0`/`no` disables `POST /api/setup/system` (the write side of agent-guided configuration returns `403 SETUP_DISABLED`; the public `GET /api/setup` status stays). Lock down locked-down deployments |
| `SAP_OPEN_BROWSER` | ❌ | _(on)_ | Auto-open the guided-setup page in the default browser (v0.17). Only ever fires in **unconfigured mode** (double-click the downloaded binary → browser opens `http://127.0.0.1:3000/setup` with copyable agent-handoff text); configured deployments never pop a browser. `off` disables for headless/server runs |
| `SAP_API_KEY` | ❌ | _(off)_ | Bearer token for all `/api/*` (see the README [Authentication](../README.md#authentication-optional) section); set it on any non-loopback deployment. Runtime-switchable via `PUT /api/settings` |
| `SAP_ADT_BASE_URL` | ❌ | `http://<ashost>:50000` | ADT channel base URL (`/api/adt/**`, `/api/dumps*`, navigation/tests/debug/cts); an explicit empty string disables ADT. Per-system override: `sap_systems.toml` `[systems.<name>.adt]` |
| `SAP_DRAIN_SECS` | ❌ | `5` | Graceful-shutdown drain window (seconds): `/ready` answers 503 + `Retry-After` while in-flight requests finish; `0` = stop immediately |
| `SAP_GATEWAY_FILE` | ❌ | `./sap_gateway.toml` | Hot-settings persistence file (`PUT /api/settings` writes here; holds the API key in plaintext — keep it 0600) |
| `SAP_OAUTH_STATE_FILE` | ❌ | `./sap_oauth_state.json` | OAuth authorization_code refresh-token store (BTP trial flows; 0600) |
| `SAP_ABAPGIT_PLUGIN` | ❌ | _(on)_ | abapGit plugin switch: `off`/`false`/`0`/`no` disables the `/api/repos/**` surface and the plugin install/uninstall endpoints (`503 PLUGIN_DISABLED`). Does **not** affect `export`/`import` `engine=abapgit` — that is core gateway capability (v0.26), not the plugin face |
| `SAP_SDK_HOST_PATH` | ❌ | — | Docker only: absolute **host** path of the Linux SDK directory, mounted into the container at `/app/nwrfcsdk` (see the README [Docker](../README.md#option-2-docker-deployment) section) |

> **Production deployment tip**: do not bake `.env` into the image layer. Use your orchestration system's secret injection (K8s Secret / Docker Swarm secret) instead.

## Guided setup (v0.17)

You no longer need a config file to boot. With no `sap_systems.toml` and no `SAP_*` connection vars the gateway starts in **unconfigured mode** — alive and listening, business endpoints answering `503 SYSTEM_NOT_CONFIGURED` — and an agent (or you) can configure it over HTTP:

```bash
# What's missing + the field checklist to interview the user with (public)
curl http://127.0.0.1:3000/api/setup

# Write a system: validated → real test connection → persisted → hot-loaded, no restart
curl -X POST http://127.0.0.1:3000/api/setup/system -H "Content-Type: application/json" \
  -d '{"name":"a4h","ashost":"vhcala4h","sysnr":"00","client":"001",
       "user":"developer","passwd":"${SAP_A4H_PASSWD}"}'
```

The write is fail-safe by construction: nothing hits disk until the connection parameters are validated **and** a real RFC connection succeeds (bad host/password → `502 SETUP_CONNECT_FAILED`, file untouched). Success appends to `sap_systems.toml` (existing entries preserved) and hot-loads the system immediately; the first system becomes the default, more can be added the same way later. Errors: `409 SETUP_NAME_EXISTS` / `409 SYSTEM_SYSID_CONFLICT`, `403 SETUP_DISABLED` (deployer set `SAP_SETUP=off`). The full agent workflow is documented in [AGENTS.md](../AGENTS.md) → "First-run setup".

**Zero-click onboarding**: on a desktop machine, unzipping the prebuilt binary and double-clicking it is the whole story — the gateway starts unconfigured, **automatically opens your browser** at `http://127.0.0.1:3000/setup`, and that page hands you a copy-paste message for your AI assistant (the address is filled in automatically). Paste it to Claude Code / Cursor / Copilot CLI and answer its questions; the page turns green the moment the system goes live. `SAP_OPEN_BROWSER=off` suppresses the popup (servers/headless); configured deployments never auto-open.

## Multiple systems (v0.16)

One gateway process can connect to **N SAP systems at once**. Define them in `sap_systems.toml` (template: `sap_systems.toml.example`; path via `SAP_SYSTEMS_FILE`):

```toml
[systems.a4h]
ashost = "vhcala4h"
sysnr  = "00"
client = "001"
default = true                    # unprefixed paths route here (exactly one)

[systems.a4h.auth.basic]
user = "developer"
passwd = "${SAP_A4H_PASSWD}"      # ${VAR} env interpolation — secrets stay in .env, this file can be committed

[systems.prd]
ashost = "sap-prd.example.com"
sysnr  = "10"
client = "100"
pool_size = 4                     # optional per-system overrides (fall back to the .env globals)
read_only = true                  # e.g. keep production read-only while dev stays writable

[systems.prd.auth.basic]
user = "rfc_gateway"
passwd = "${SAP_PRD_PASSWD}"
```

Credentials live in per-system `[systems.{name}.auth.*]` blocks (`basic` / `sso2` / `plugin` / `oauth`, mutually exclusive, optional `snc` overlay) since v0.21 — the old flat `user`/`passwd` keys were removed. See `sap_systems.toml.example` and [AGENTS.md §13](../AGENTS.md) for the SSO/SNC/OAuth/plugin forms. Note the TOML table scoping: a system's scalar keys (`default`, `pool_size`, `read_only`…) must sit **before** its `auth`/`adt` subtable headers.

**Relationship to `.env`** — three layers: built-in defaults ← `.env` (gateway-global switches: listen address, API key, rate limit, runtime mode…; plus global defaults for pool size / timeouts / read-only / ADT) ← per-system fields in the toml. Connection params are either/or: with the toml present it fully defines the system set; without it the `SAP_*` vars synthesize a single system named `default` (zero change for existing deployments).

**URLs**: unprefixed paths keep hitting the default system; every `/api/*` endpoint also has a scoped form — `/api/s/{system}/rfc`, `/api/s/prd/functions/ZFOO`, `/api/s/prd/ready`. `GET /api/systems` lists everything. Registry entries carry their `system`; the flat port `/api/invokes/{alias}` routes by entry. MCP tools take an optional `system` argument.

**Multiple clients of one system are fine**: several entries with the same `ashost`/`sysnr` but different `client` are fully supported (repository objects are cross-client in SAP, so signatures are identical; each entry keeps its own pool / ADT / registry namespace).

**Hard limit**: **different backends** must not share a SYSID — the SDK's descriptor cache is partitioned by SYSID, so two hosts answering to the same SID (cloned dev containers!) would silently marshal with each other's signatures. The gateway registers SYSIDs on first connect and quarantines cross-backend conflicts with `503 SYSTEM_SYSID_CONFLICT` (same-backend entries are exempt).
