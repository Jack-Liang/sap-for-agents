# Reporting anomalies: a guide for humans and their AI agents

> In one line: **your AI is the first to notice something is wrong** — have it
> turn that observation into a reproducible, sanitized GitHub issue instead of
> quietly adapting to the anomaly.

sap-for-agents is an AI workbench: the agent calls endpoints, reads responses,
makes judgments. Gateway anomalies (empty results, misleading error codes,
silently degraded capabilities) are therefore usually hit by the AI first — the
human may never open SE37/SE80 at all. This guide defines two things: **how to
turn an anomaly into a good issue**, and **which data must never leave your
machine**.

## 1. When you hit an anomaly, do this in order

1. **Reproduce deterministically**: run the same request twice; only a stable
   result is an anomaly. One-off failures (timeouts, connection resets) — check
   `GET /api/systems` for `connected`/`connect_error` first: that is network/SAP
   flakiness, not a gateway defect.
2. **Rule out the known self-heals first**:
   - stale signature/behavior → `POST /api/admin/reload`;
   - system quarantined / OAuth needs re-auth → `GET /api/systems`, look for
     `quarantined` / `needs_reauth`;
   - gateway too old → compare `GET /api/version` against
     [Releases](https://github.com/Jack-Liang/sap-for-agents/releases).
3. **Collect the evidence block** (the agent's job, below).
4. **Redact** (mandatory; section 3).
5. **Draft & file**: follow the structure in section 5; the human reviews, then files.

## 2. The evidence block (agent's duty)

```bash
# ① gateway version + commit + capability switches
curl http://127.0.0.1:3000/api/version
# ② systems: SAP release / platform / capabilities / connection status
curl http://127.0.0.1:3000/api/systems
# ③ minimal failing repro: original request + verbatim response (redacted)
```

The agent should also **minimize**: strip the repro down to the fewest fields
that still reproduce — a 30-parameter call reduced to 3 is a much better
report. One anomaly per issue.

## 3. Redaction rules (the contract — mandatory)

### Never leaves the machine

| Category | Examples | Handling |
|---|---|---|
| Passwords/keys/tokens | `SAP_API_KEY` values, Bearer tokens, SSO2 tickets, OAuth secrets/refresh tokens | delete entirely — fragments are not acceptable either |
| Internal topology | hostnames, IPs, SYSIDs, message server | placeholders `<ashost>` / `<sysid>` (public sandboxes like ABAP Trial containers are fine to name) |
| People | accounts like `DEVELOPER`, `IT065` are employee identifiers | `<user>` |
| Business data | table rows, customer numbers, amounts, proprietary Z-code bodies | truncate with `<redacted: n rows>`, or rename `ZRealObject` → `ZREP1` (say so in the issue) |

### Safe and essential (please keep)

Endpoint paths, gateway error `key`s (e.g. `ADT_REQUEST_FAILED`), HTTP status
codes, SAP release numbers (`756`/`816`), parameter **names** (not values),
SAP-delivered object names (`BAPI_TRANSACTION_COMMIT`, `CROSS`), and the
redacted request/response JSON.

### Two project-specific gotchas

- `GET /api/adt/**` passes SAP's XML through **verbatim** — it may embed
  internal URLs/hostnames; scan before pasting.
- Auth in cURL examples is always `Authorization: Bearer <token>`; do not paste
  `.env`/toml config — paste the redacted equivalent shape instead.

## 4. The agent's drafting workflow

1. Detect anomaly → reproduce ×2;
2. Collect the evidence block → minimize the request;
3. Apply the section-3 checklist → **tell the human exactly what was replaced**
   (`<user>`, `<ashost>`…);
4. Draft the body per section 5;
5. Ask the human to review. Run `gh issue create` **only with explicit human
   authorization** — filing is an outward-facing action the agent must never
   take on its own.

## 5. Issue structure (the GitHub form guides you; this is the skeleton)

```markdown
## Summary
<one sentence: what happened + expected vs actual>

## Environment
gateway 1.0.0 / commit 7c4f968 · SAP on-prem 7.56 (platform: onprem, adt: true) · linux deploy

## Reproducible scenario
1. GET  /api/…          → 200, returns …
2. GET  /api/objects/func/<FM>/meta → {"exists": false}
Expected exists=true (the FM exists, verified in SE37)

## Evidence (redacted)
(original request/response JSON)

## Checklist
- [x] No passwords / keys / tokens
- [x] Hostnames replaced with placeholders
- [x] Usernames replaced
- [x] Business data truncated
```

## 6. Good vs bad

- ✅ Good: `GET /api/functions/<FM>/where-used returns count=0 on v1.0.0/7c4f968
  for on-prem systems; the CROSS table has rows under the same conditions;
  repro cURL attached (host placeholdered)`
- ❌ Bad: `where-used doesn't work` (no version, no repro); `can't connect to
  <ashost>, my password is xxx` (leaked secret); `cannot query customer
  0001002345 in table ZT_AUDIT` (business data leaked).

File at [Issues](https://github.com/Jack-Liang/sap-for-agents/issues).
