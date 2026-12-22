# Agent Instructions (`agent-hooks`)

`agent-hooks` is a universal lifecycle hook shim, installer, and optional daemon for AI coding agent harnesses.

Read [CONTRIBUTING.md](CONTRIBUTING.md) for detailed recipes and PR checklists.

## Workspace layout

```
crates/
├── agent-hooks-protocol/  # Pure data types: AgentEvent, AgentLifecycle, PromptDecision, Context, JSON-RPC
├── agent-hooks-adapters/  # Single DeclarativeAdapter engine + builtin/<id>/adapter.json (+ assets/)
├── agent-hooks-history/   # Opt-in conversation history store + search + migrations
├── agent-hooks-core/      # Daemon, session tracker, prompt mediator, enricher, plugin loader
├── agent-hooks-client/    # Async Rust client SDK
└── agent-hooks-cli/       # `agent-hooks` binary (hook shim, install/uninstall, status, daemon, dev, adapter, answer, start/exec/models)
schemas/adapter-manifest.v1.json  # JSON Schema source of truth for adapter manifests
scripts/gen-adapter-table.py      # Regenerates README.md Supported Harnesses table (checked in CI)
skills/                           # Agent skills (also symlinked under .agents/skills/)
```

## Non-negotiable rules

1. **One declarative engine — no per-harness Rust adapters.**
   - New harnesses are pure JSON under `crates/agent-hooks-adapters/builtin/<id>/adapter.json` (plus `builtin/<id>/assets/` only for plugin-based harnesses using `stage_assets`).
   - `crates/agent-hooks-adapters/build.rs` embeds `builtin/` automatically — no registry edits needed.
   - Touch Rust only for genuinely new `AgentLifecycle` concepts, new `InstallOp` mechanisms, or native transcript importers.
2. **Never guess hook contracts or payload keys.**
   - Every event name, extraction key, config path, and response template must come from official upstream documentation or captured live payloads (`agent-hooks hook <id> --event <HostEvent> --capture-fixtures <dir>`).
   - Never copy another harness's `events`, `continue`, or `extraction` block blindly; sharing a JSON shape is not proof of parity.
   - New adapters without a live run MUST set `"unverified": true` at the top level and omit `verified_against`. Only clear `unverified` and set `verified_against` after running live verification (`skills/verify-harness/SKILL.md`) and confirming with the user.
3. **Keep `manifest.rs`, JSON Schema, and `adapter validate` in lockstep.**
   - Any change to manifest structs in `crates/agent-hooks-adapters/src/manifest.rs` MUST update `schemas/adapter-manifest.v1.json` and validation checks in `crates/agent-hooks-cli/src/commands/adapter.rs` in the same commit.
   - `all_builtin_manifests_conform_to_json_schema` in `crates/agent-hooks-adapters/tests/manifest_declarative_test.rs` enforces schema conformance on every builtin.
4. **Never mutate the user's real harness configs during development or tests.**
   - Always isolate manual testing and verification with a temporary `HOME` and `--socket <tmp>/ah.sock`, and never reuse `/tmp/agent-hooks.sock`.
5. **Keep the hook shim fail-open and fast (`<2ms` local path).**
   - Infra failures (daemon down, parse errors, missing local scripts, panics) must never block the agent or exit non-zero.
   - Only `mode: exit2` with an explicit deny/ask verdict exits with code `2`.
   - Keep installer matchers broad (`"*"` or omitted for `group` shape); per-tool filtering belongs in agent-hooks local hooks / daemon subscriptions.
6. **Keep the README adapter table current.**
   - After adding or modifying any builtin `adapter.json`, run `scripts/gen-adapter-table.py`. CI fails on `scripts/gen-adapter-table.py --check`.
7. **Commits & cross-platform hygiene.**
   - Use conventional commits (`feat(adapters): ...`, `fix(cli): ...`, `docs: ...`). Do not add `Co-authored-by` or generated-by footers.
   - Respect Windows/Linux/macOS portability (`HOME`/`USERPROFILE`, forward-slash Windows drive paths in hook commands, `#[cfg(unix)]` / `#[cfg(windows)]` gates).

## Repo skills

Use these skills when performing the corresponding workflows:

- **Onboard a new harness:** `.agents/skills/onboard-harness/SKILL.md`
- **Verify a harness live:** `.agents/skills/verify-harness/SKILL.md`
- **Cut a release:** `.agents/skills/release-agent-hooks/SKILL.md`

## Required checks before finishing

Run the checks matching your changes (CI runs all three):

```bash
scripts/gen-adapter-table.py --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

When adding or editing an adapter manifest, also run:

```bash
cargo run -p agent-hooks-cli -- adapter validate crates/agent-hooks-adapters/builtin/<id>/adapter.json
```
