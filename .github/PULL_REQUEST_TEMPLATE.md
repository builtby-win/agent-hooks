## Summary

<!-- What changed and why? -->

## Type of change

- [ ] New harness adapter (`builtin/<id>/adapter.json`)
- [ ] Verify/update existing adapter
- [ ] Engine / CLI / daemon / protocol change
- [ ] Docs / skills / tooling

## Checklist

- [ ] `scripts/gen-adapter-table.py --check` passes (README adapter table is up to date)
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings` passes
- [ ] `cargo test --workspace --locked` passes

### If adding or updating a harness adapter

- [ ] `agent-hooks adapter validate crates/agent-hooks-adapters/builtin/<id>/adapter.json` passes
- [ ] Added/updated `crates/agent-hooks-adapters/tests/manifest_<id>.rs`
- [ ] Verification status is accurate:
  - Live-verified via `skills/verify-harness/SKILL.md` (`verified_against` set to `<cli> --version`, `unverified` omitted), **OR**
  - Docs-only (`"unverified": true` set, `verified_against` omitted)

### If modifying manifest structs (`manifest.rs`)

- [ ] Updated `schemas/adapter-manifest.v1.json`
- [ ] Updated validation in `crates/agent-hooks-cli/src/commands/adapter.rs`
- [ ] Updated `README.md` and `skills/onboard-harness/SKILL.md`
