# Contributing to `agent-hooks`

Thanks for contributing! `agent-hooks` is built around a single declarative adapter engine (`DeclarativeAdapter`) so most new harness integrations require **zero Rust code** — just a JSON manifest and tests.

If you are using an AI coding agent in this repo, see [AGENTS.md](AGENTS.md) and the built-in skills under [`.agents/skills/`](.agents/skills/).

---

## 1. Adding a New Harness Adapter

Full agent-ready walkthrough: [`skills/onboard-harness/SKILL.md`](skills/onboard-harness/SKILL.md).

### Quick path

1. **Research the official hook/plugin contract first.**
   - Confirm exact config file paths, host event names (case-sensitive), stdin JSON keys, stdout/exit-code response dialect, timeouts, and any trust/activation steps.
   - Do not ship an adapter guessed from marketing claims.
2. **Scaffold the manifest:**
   ```bash
   # Standalone scaffold (writes ~/.config/agent-hooks/adapters/<id>/adapter.json + fixtures/)
   agent-hooks adapter new <id>

   # Or extend an existing builtin with a similar dialect:
   agent-hooks adapter new <id> --extends claude-code

   # Or scaffold directly into a custom directory (e.g., workspace temp dir):
   agent-hooks adapter new <id> --dir /tmp/my-adapters
   ```
   IDs must use lowercase ASCII letters, digits, `-`, or `_`.
3. **Capture and annotate real fixtures** (when you have access to the CLI):
   ```bash
   echo '<real payload json>' \
     | agent-hooks hook <id> --event <HostEvent> \
       --capture-fixtures ~/.config/agent-hooks/adapters/<id>/fixtures/
   ```
   Add `expect_event`, `decision`, and `expect_response` to each fixture. `adapter test` reads top-level `event_hint` automatically and checks `expect_event` (`type`, `session_id`, `tool_name`, `prompt`, `cwd`, `status`, `flavor_text`, `questions_count`) plus `expect_response`.
4. **Fill in the manifest completely:**
   - `presence.binaries`: executables beyond `agent_cli.executables` that mean the harness is installed (an editor's shell command). Detection never looks at config files or directories.
   - `detect`: `harness_hint`, real fixture-verified `payload_keys_any`, and `event_names`.
   - `install`: use an existing op (`json_hooks`, `toml_hooks`, `toml_list_hooks`, `stage_assets`, `run_command`, `json_edit`, `status_line`). Keep matchers `"*"` (or omit via `entry_shape: "group"` when the host rejects matchers on tool-less events). Set gate timeouts `>= 600` (above the ~330s daemon hold budget) and short observe timeouts (`3`–`30`s) where documented.
   - `events`: explicit per-product host event map (`lifecycle`, `capability`, optional `verdicts`, `demote_when`, `demote_when_subagent`, `entry_shape`, `install: false` for normalize-only aliases).
   - `extraction` & `extraction_overrides`: true host key first; include `flavor_text` paths per hook where meaningful display text exists.
   - `response`: match the host's exact dialect (`gate`, `observe: {}`, `continue`, `response_overrides`, `defer_overrides`, `inject`, `mode: "json" | "exit2"`).
   - `agent_cli` (optional): verified `executables`, `documentation`, `recipe_source`, and tokenized `resume` / `start` / `exec` / `models` / `yolo_args` recipes from the CLI's own `--help`.
   - `unavailable`: lifecycle events the harness cannot emit.
   - `notes.post_install`: any trust prompts, workspace-trust dialogs, or restart steps the user must perform.
5. **Validate and test offline:**
   ```bash
   agent-hooks adapter validate ~/.config/agent-hooks/adapters/<id>/adapter.json
   agent-hooks adapter test ~/.config/agent-hooks/adapters/<id>/adapter.json
   ```
6. **Move into `builtin/` and add Rust manifest tests:**
   ```bash
   mkdir -p crates/agent-hooks-adapters/builtin/<id>
   cp ~/.config/agent-hooks/adapters/<id>/adapter.json crates/agent-hooks-adapters/builtin/<id>/adapter.json
   ```
   - For plugin-based harnesses (`stage_assets`), place bridge files under `crates/agent-hooks-adapters/builtin/<id>/assets/<key>` and reference `<key>` via `"embedded"`.
   - Add `crates/agent-hooks-adapters/tests/manifest_<id>.rs` covering event parsing, extraction, response dialects (allow/deny/ask/defer/continue/observe), and edge cases.
7. **Set verification status honestly:**
   - **Live-verified** (exercised end-to-end against the real CLI using [`skills/verify-harness/SKILL.md`](skills/verify-harness/SKILL.md)): omit `unverified` (or `false`) and set `verified_against` on `versions.v1` to the tested `<cli> --version`.
   - **Docs-only** (built from official docs without a live CLI run): set `"unverified": true` at the top level and omit `verified_against`. State this clearly in your PR description.
8. **Regenerate the README table:**
   ```bash
   scripts/gen-adapter-table.py
   ```

### Adapter PR checklist

- [ ] `crates/agent-hooks-adapters/builtin/<id>/adapter.json` (plus `assets/` if plugin-based)
- [ ] `crates/agent-hooks-adapters/tests/manifest_<id>.rs`
- [ ] `unverified: true` OR `verified_against` backed by a live `verify-harness` run
- [ ] `presence` and `notes.post_install` populated accurately
- [ ] `agent-hooks adapter validate crates/agent-hooks-adapters/builtin/<id>/adapter.json` passes
- [ ] `scripts/gen-adapter-table.py --check` passes (README table updated)
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings` passes
- [ ] `cargo test --workspace --locked` passes (includes `all_builtin_manifests_conform_to_json_schema`)

---

## 2. Graduating a Docs-Only Adapter to Verified

Several builtin adapters ship with `"unverified": true` (see the Supported Harnesses table in [README.md](README.md)). To graduate one:

1. Run the full end-to-end checklist in [`skills/verify-harness/SKILL.md`](skills/verify-harness/SKILL.md) against an isolated temp `HOME` and `--socket`.
2. Fix any manifest/extraction/dialect discrepancies uncovered during the live run and add regression tests in `tests/manifest_<id>.rs`.
3. Remove `"unverified": true` and set `"verified_against": "<version>"` on `versions.v1`.
4. Run `scripts/gen-adapter-table.py` and include both `adapter.json` and `README.md` in your PR.

---

## 3. Adding a New Manifest Field or `InstallOp`

Manifests deserialize with `#[serde(deny_unknown_fields)]` and are checked against `schemas/adapter-manifest.v1.json`. When adding a manifest field or installer operation, update **all** of these in the same PR:

1. `crates/agent-hooks-adapters/src/manifest.rs` — struct/enum field + `extends` merge logic (`merge_version` / `merge_response` / etc.) + `validate()` if needed.
2. `schemas/adapter-manifest.v1.json` — matching schema property/definition with a clear description.
3. Runtime implementation:
   - Parsing/rendering: `crates/agent-hooks-adapters/src/declarative.rs`
   - Install/uninstall/status: `crates/agent-hooks-cli/src/commands/install.rs`, `uninstall.rs`, `status.rs`, `list.rs`
4. Offline validation: `crates/agent-hooks-cli/src/commands/adapter.rs` (`validate_manifest`).
5. Documentation: `README.md` (Adapter manifest reference) and `skills/onboard-harness/SKILL.md`.
6. Unit tests in `agent-hooks-adapters` and `agent-hooks-cli`.

---

## 4. Adding a New `AgentLifecycle` Variant

Only add a new lifecycle variant when a harness emits a genuinely distinct lifecycle concept that no existing variant represents. Eight compiler-guided touch points:

1. `crates/agent-hooks-protocol/src/lifecycle.rs` — variant + `name()` + `derived_status()`.
2. `crates/agent-hooks-adapters/src/manifest.rs` — `LifecycleRef` variant + `as_str()` + `from_normalized()`.
3. `crates/agent-hooks-adapters/src/declarative.rs` — `build_lifecycle` arm.
4. `schemas/adapter-manifest.v1.json` — add the PascalCase, lowercase, and snake_case forms to `$defs.LifecycleRef.enum`.
5. `crates/agent-hooks-cli/src/commands/user_hooks.rs` — add to `KNOWN_LIFECYCLES`.
6. `crates/agent-hooks-cli/src/commands/dev.rs` — add `lifecycle_name` arm.
7. Run `cargo check --workspace` and satisfy any remaining exhaustive match arms.
8. Add manifest/protocol tests and update `README.md` + `skills/onboard-harness/SKILL.md`.

---

## 5. Adding a History Transcript Importer

- Builtin Rust importers live in `crates/agent-hooks-adapters/src/importers/<id>.rs` and are wired in `crates/agent-hooks-adapters/src/importers/mod.rs`.
- Keep importers portable across macOS, Linux, and Windows (`$HOME`/`USERPROFILE`), and add backfill tests under `crates/agent-hooks-cli/tests/backfill_*.rs`.
- External/user-tier adapters can instead declare `history_backfill` per OS in their manifest (never honored in the untrusted project tier).

---

## 6. Development & Testing Rules

- **Never modify your live harness configs** when developing or running manual tests. Use `HOME=$(mktemp -d)` and `--socket <tmp>/ah.sock`.
- **Keep tests hermetic:** isolate from host `PATH`, `HOME`, `XDG_*`, and running daemons.
- **Conventional commits:** `feat(scope): summary`, `fix(scope): summary`, `docs: summary`, `chore(adapters): summary`. Keep commit messages concise and focused on what changed and why.
- **Required CI checks:**
  ```bash
  scripts/gen-adapter-table.py --check
  cargo clippy --workspace --all-targets --locked -- -D warnings
  cargo test --workspace --locked
  ```
