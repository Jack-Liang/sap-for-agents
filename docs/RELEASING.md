# Releasing a New Version (Maintainers)

1. Commit all changes and pass the local gates (CI enforces each of these):
   ```bash
   cargo fmt --check                          # format gate (fmt job)
   cargo clippy --all-targets -- -D warnings  # lint gate — cargo check/test do NOT report these
   cargo test                                 # unit tests (no SAP needed)
   cargo build --release
   python3 scripts/check_docs_bilingual.py    # README/AGENTS EN↔zh-CN consistency
   # With a real SAP environment, additionally run integration tests (tests/, marked #[ignore]):
   # DYLD_LIBRARY_PATH=./nwrfcsdk/lib/darwin-aarch64 cargo test -- --ignored
   ```
2. Add a section at the top of [`CHANGELOG.md`](../CHANGELOG.md) (match the existing entries' format)
3. Bump the `version` field in `Cargo.toml` — **and stage `Cargo.lock` in the same commit** (rust-analyzer regenerates it the moment `Cargo.toml` changes; a toml/lock mismatch breaks `cargo build --locked`)
4. Tag and push; CI automatically builds Linux/macOS/Windows binaries and uploads them to the GitHub Release:
   ```bash
   git tag v0.3.0
   git push origin v0.3.0
   ```
5. Windows binaries are produced by CI automatically (a `.def` + `lib.exe` generates a stub import library to work around the MSVC linking restriction), so maintainers don't need to build by hand. To reproduce CI's stub linking locally, run this in an "x64 Native Tools Command Prompt":
   ```powershell
   lib /def:sapnwrfc.def /machine:x64 /out:nwrfcsdk\lib\windows-x86_64\sapnwrfc.lib
   cargo build --release
   ```
6. If endpoints, behaviors, or the setup flow changed, sync the Agent Skill snapshot in [Jack-Liang/sap-for-agents-skills](https://github.com/Jack-Liang/sap-for-agents-skills): update its `skills/sap-for-agents/references/` docs against the new gateway version, bump the `gateway_version` marker in SKILL.md (and the skill version in its README changelog), and push there too — the skill's bundled docs are a point-in-time snapshot and drift until synced (the gateway's live `/agents.md` mitigates this, but the snapshot is what fresh installs see).

> CI workflow: [`.github/workflows/release.yml`](../.github/workflows/release.yml). Changes to [build.rs](../build.rs) let the `SAP_SDK_DIR` environment variable point to any SDK install directory, for use with Docker / CI / custom paths.
> After the workflow goes green: `gh release edit vX.Y.Z --title "…" --notes-file <file>` to replace the generated notes with the CHANGELOG section, and verify the five platform assets.
