# Pull Request

## Summary

<!-- One coherent concern per PR. What changed and why. -->

## Plan reference

<!-- Which plan step/sub-step this implements, e.g. "Section 6 / worktree reads". -->

## Verification

<!-- Paste ACTUAL observed output, not intentions. Every box must be checked
     before requesting review. If a command does not apply yet (e.g. cargo
     commands before the workspace skeleton lands), say so explicitly. -->

- [ ] `cargo metadata --locked --format-version 1` -> clean
- [ ] `cargo fmt --all --check` -> clean
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings` -> clean
- [ ] `cargo test --workspace --locked` -> all tests pass
- [ ] gitleaks secret scan (local pre-commit or CI `guardrails` workflow) -> clean
- [ ] New/changed behavior covered by focused regression tests
- [ ] Docs updated when behavior, commands, or boundaries changed

Output:

```text
<paste output here>
```

## Risk & rollback

<!-- Blast radius if this is wrong, and how to revert. -->