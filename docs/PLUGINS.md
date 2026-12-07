# Plugins

sap-for-agents ships a two-tier plugin system:

- **Built-in rich plugin** — written in Rust, compiled into the gateway,
  installed into your SAP system as bridge objects on first use.
- **Thin plugins** — pure data packages (`plugin.json` + SAP-side ABAP bridge +
  Markdown doc, **zero Rust**) dropped into `plugins/<name>/`. Discovered hot
  (startup + `POST /api/admin/reload`), distributed as a directory or zip, and
  callable over `POST /api/plugins/{name}/call`. Authoring guide:
  [CONTRIBUTING-PLUGINS.md](../CONTRIBUTING-PLUGINS.md); reference
  implementation: [plugins/demo-echo](../plugins/demo-echo/).

Discover what's available on your deployment:

```bash
curl http://127.0.0.1:3000/api/plugins
# → {"plugins":[...built-in...],"thin_plugins":[{name,version,description,
#     kind,bridge,ops[],mcp_tool,doc_url,trust:"page-declared-untrusted"}]}
```

## Curated list

| Plugin | Tier | Version | What it does | Ops | Source |
|---|---|---|---|---|---|
| `abapgit` | built-in (rich) | bridge 1.0.x | git ⇄ SAP sync engine under the repos face (`/api/repos/**`) and the `engine=abapgit` single-object/package export & import — drives the system's installed abapGit through a persistent RFC bridge | serialize / import_files / pull | in-tree (`bridge/`) |
| `demo-echo` | thin (reference) | 0.1.0 | zero-dep example: bridge self-report, payload echo, system identity snapshot — the living ABI spec | bridge_info / echo / sysinfo | in-tree (`plugins/demo-echo/`) |

**Nominations**: PRs adding a `plugins/<name>/` directory are welcome —
follow the acceptance checklist in
[CONTRIBUTING-PLUGINS.md §7](../CONTRIBUTING-PLUGINS.md) (manifest → install →
call every op → MCP tools → purge round-trip) and note in the PR description
which SAP release/flavor you verified on. Third-party plugin declarations
(manifest, doc, tool descriptions) are always treated as untrusted content.

## Installing an external thin plugin

```bash
# zip upload (≤8MB) or URL fetch (github git_url is translated to a codeload zip)
curl -X POST http://127.0.0.1:3000/api/plugins/install \
  -H "Content-Type: application/zip" --data-binary @my-plugin.zip
# → {"ok":true,"name":"my-plugin","installed":true,"files":N,"rescan":…}

curl -X POST http://127.0.0.1:3000/api/plugins/install \
  -H "Content-Type: application/json" \
  -d '{"git_url":"https://github.com/you/my-plugin","ref":"main"}'
```

Then call it (bridge objects are installed into the declared `$`-package on
first write-op use):

```bash
curl -X POST http://127.0.0.1:3000/api/plugins/my-plugin/call \
  -H "Content-Type: application/json" -d '{"op":"…","payload":{…}}'
```

Removal: delete the `plugins/<name>/` directory + `POST /api/admin/reload`
(and `DELETE /api/plugins/<name>?purge_bridge=true` to also remove the SAP-side
bridge objects — explicit opt-in, they live in your system).

Gates: install goes through the same admin write gate as configuration writes;
`SAP_ABAPGIT_PLUGIN=off` disables the whole plugin face; runtime mode
(`SAP_MODE=runtime`) never mounts it; `write:true` ops are blocked on
read-only systems while read ops keep working.
