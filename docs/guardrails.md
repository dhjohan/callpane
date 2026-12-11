# Regression guardrails

This document is the architect's ledger for the errors this project stumbled
upon: what happened, what the root cause was, and what now makes the error
impossible to repeat silently.

Three enforcement layers, in order of increasing strength:

| Layer | Where it lives | What it guarantees | How to run it |
| --- | --- | --- | --- |
| Restriction lints | crate-level `#![deny(...)]` in every `src/lib.rs` and `bin/callpane/src/main.rs`, configured by `clippy.toml` | Production code cannot crash, unwrap, or discard a result silently | `cargo clippy --workspace --all-targets --locked -- -D warnings` |
| Architectural tests | `crates/fd-core/tests/architecture.rs` (workspace rules), `crates/fd-analysis/tests/architecture.rs` (engine rules), `crates/fd-git/src/manifest.rs` unit tests (path/byte rules) | Dependency direction, no hash iteration in output paths, contracts-only `fd-core`, no process spawning, target/pinning fidelity | `cargo test --workspace --locked` |
| Targeted regression tests | the existing per-feature suites (`fd-git/tests/*`, `crates/fd-core/tests/contracts.rs`, ...) | Each specific past error stays fixed | `cargo test --workspace --locked` |

The lints are crate-level attributes rather than workspace lints on purpose:
they cover production code while leaving integration tests and
`#[cfg(test)]` modules free to panic, with `clippy.toml` relaxing them for test
code (`allow-unwrap-in-tests`, `allow-expect-in-tests`,
`allow-panic-in-tests`).

## Error catalogue

### Fixed before the guardrails existed (root cause verified fixed)

| Error | Root cause | Guardrail |
| --- | --- | --- |
| `Range{a:b,c}` and `Range{a,b:c}` produced the same session identity | identity key joined fields with `:` without length prefixes | `identity_key_covers_every_semantic_field` (fd-core) |
| Three `serde_json` RUSTSEC advisories reached the lockfile | unpinned minor version drifted across a security fix | `cargo audit` job in CI; `--locked` everywhere |
| `fd-git` declared an unused `fd-core` dependency; lockfile drifted with it | a dependency added "to keep the link alive" | `dependency_direction_matches_the_documented_graph` |
| External Git filter drivers could still be selected (upper-case sections, dotted headers, `filter.*.required`, include files) | config names are case-insensitive and the policy checked a subset of keys | `adversarial_config.rs` suite |
| `C:foo` escaped the worktree root on Windows | prefix-only paths are neither absolute nor rooted, and `Path::join` replaces the base | `rooted_and_prefix_paths_are_invalid_path` |
| Symlink target bytes were lossy off Unix | stable std has no byte-oriented `OsStr` outside Unix | `broken_symlink_returns_target_bytes` |
| A default repository got CRLF->LF conversion | `core.eol` (and `native`) drove canonicalization, but `core.eol` only steers checkout | `native_eol_without_autocrlf_converts_nothing_on_either_platform` |
| A valueless `core.autocrlf` key was handled but untested | `Some(None)` is Git's implicit true | `text_conversion` boolean test |
| A large packed blob was fully decoded just to sniff 8000 bytes | no bounded partial read was used | `packed_blob_beyond_budget_is_skipped_with_a_notice_not_a_full_decode` |
| An oversized worktree file could compare as identical to HEAD | content hash unavailable, and an unknown OID was treated as equal | `oversized_worktree_file_yields_a_notice_and_never_an_identical_content_claim` |
| `let _ = emit(ShutdownComplete)` swallowed a terminal event | a discard written as a statement | `clippy::let_underscore_untyped`, `clippy::let_underscore_must_use` |
| A poisoned-lock test asserted a tautology | the test checked the lock, not the session | `poisoned_event_lock_does_not_block_shutdown_or_draining` now opens a real session |

### Found in this audit and now fixed (the root causes were NOT fixed before)

| Error | Root cause | Guardrail |
| --- | --- | --- |
| Source views re-resolved revision names (`HEAD`, `from`, `to`) on every selection, so a ref moving between open and select changed the bytes shown | the manifest's pinned OIDs existed but were not the read path; `read_revision_bytes` took a revspec, so it *could* re-resolve | `read_revision_bytes` now takes a `gix::ObjectId`; `a_ref_moving_between_open_and_select_cannot_change_source_bytes`, `a_local_deleted_file_reads_the_pinned_base_when_head_moves` |
| `DiffTarget::Local`'s `base_commit` and `include_untracked` were ignored by the engine (hard-coded `None, true`), so a target's identity key and its analysis disagreed | a wildcard struct pattern dropped the fields the manifest builder needed | `local_target_base_commit_reaches_the_manifest`, `include_untracked_reaches_the_manifest`; `build_snapshot` forwards both fields |
| The CLI re-truncated the same target: `--base` and untracked policy did not exist, so a local target was always `Local{None,true}` and the engine's fixed fidelity was unreachable from the headless reader | the CLI's `Target::Local` carried no fields | `base_flag_selects_the_local_base_revision`, `no_untracked_flag_changes_the_target_identity`, `an_explicit_head_base_shares_a_label_but_not_an_identity`, plus `base_flag_diffs_local_changes_against_an_explicit_base` and `no_untracked_flag_hides_untracked_files` end to end |
| An `Open` failure was emitted as `SourceViewFailed { path: [], request_id: 0 }`, so a repository or revision error rendered in the UI as a failed *selection* | one event type was reused for two different outcomes | `EngineUiEvent::OpenFailed`; `an_open_failure_is_its_own_outcome_never_a_failed_selection` (including: no empty-path selection failure may stand in for an open failure) |
| `EngineHandle::send(Shutdown)` used an unbounded `send`, despite documenting "a short bounded wait": a full queue blocked the caller forever | the documented contract was not the implemented one | `sending_shutdown_never_blocks_the_caller`; `send` now uses `send_timeout` and reports the drop |
| The CLI built manifests through `fd-git` directly, creating a second analysis path beside the engine | there was no shared headless entry point | `fd_analysis::open_snapshot`; the CLI calls it, and the dependency-direction test enforces `bin -> {fd-core, fd-git, fd-analysis}` |
| The engine carried its own byte-level copy of the language table extraction, so it could drift from `fd-git`'s | two implementations of one rule | one public `fd_git::manifest::language_for_path_bytes`; `language_for_path_bytes_matches_the_core_table_on_raw_bytes` |
| A selection whose path left the manifest was dropped silently on reload | the UI kept a view for a file the active manifest no longer contains | `a_selection_that_leaves_the_manifest_is_reported_not_silently_dropped` |
| The guardrail tables banned exactly what `fd-flow` is: `fd-grammars` as its only non-core edge and `tree_sitter` in its source | the tables were written before the crate existed, from the words of the graph instead of the crate's job | `dependency_direction_matches_the_documented_graph` allows `fd-flow -> fd-grammars`, and the no-I/O table is per-member: `fd-core` stays contracts-only (no parser, no Git) while `fd-flow` bans real I/O only — in-process parsing over supplied bytes is what "pure" means |

## Rules

- Every fix for a correctness lie (not a style problem) gets a regression test
  that fails without the fix. A test that passes on the broken code is not a
  guardrail; verify by reverting the fix and watching the test fail.
- New workspace crates enter `ALLOWED_DEPENDENCIES` in
  `crates/fd-core/tests/architecture.rs` with an explicit edge set, and the
  no-I/O table gets a row from the crate's *job*: a pure parser needs its
  parser, a contracts crate names no library at all.
- Hash collections are banned in production code because every iteration order
  that reaches output must be sorted. If a cache is ever genuinely needed, the
  escape hatch is an explicit `#[allow]` with a comment stating why iteration
  order cannot reach output.
- `fd-core` stays contracts-only and `fd-git`/`fd-analysis` never spawn a
  process; the architectural tests scan production `src/` for both.
