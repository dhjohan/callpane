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

Workspace membership and dependency edges are read from `cargo metadata`
(`--no-deps --offline`), not by re-parsing each `Cargo.toml`. That matters
because a line-level parser cannot see renamed dependencies
(`alias = { package = "actual" }`), build dependencies, target-specific
dependencies, or why a package name in the table is not the key used in the
manifest. Cargo resolves those; the test asks Cargo.

The source scans are textual heuristics, not a Rust parser. They strip comments
but not string literals, so a forbidden symbol inside a string is a finding and
`//` inside a string can hide the rest of that line. They are load-bearing but
not proof; do not treat a green run as a parse.

## Error catalogue

### Fixed before the guardrails existed (root cause verified fixed)

| Error | Root cause | Guardrail |
| --- | --- | --- |
| `Range{a:b,c}` and `Range{a,b:c}` produced the same session identity | identity key joined fields with `:` without length prefixes | `identity_key_covers_every_semantic_field` (fd-core) |
| Three `serde_json` RUSTSEC advisories reached the lockfile | unpinned minor version drifted across a security fix | `cargo audit` job in CI; `--locked` everywhere |
| `fd-git` declared an unused `fd-core` dependency; lockfile drifted with it | a dependency added "to keep the link alive" | `dependency_direction_matches_the_documented_graph`, read from `cargo metadata` for every member, every dependency kind, and renamed dependencies |
| The documented dependency graph omitted the CLI's legitimate `fd-git` edge while permitting an undocumented `callpane -> fd-flow` edge that would recreate a second analysis path | the allowed table was written from intention, not from the binary's actual job | AGENTS.md now documents `bin/callpane -> fd-git` (discovery, typed errors, render DTOs) and the test forbids `callpane -> fd-flow` |
| New workspace packages escaped the dependency guardrail entirely | the member list was a hard-coded table | `cargo_metadata()` discovers packages, so an unlisted member fails with "not in ALLOWED_DEPENDENCIES" |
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
| `EngineHandle::send(Shutdown)` used an unbounded `send`, despite documenting "a short bounded wait": a full queue blocked the caller forever | the documented contract was not the implemented one | `sending_shutdown_never_blocks_the_caller` now also asserts the dropped command is *reported* as dropped; `send` uses `send_timeout` and returns a bool |
| `open_snapshot` fixed generation to 0, so two reads of the same moving target shared an identity even when the pinned OIDs differed | generation alone cannot distinguish headless reads, and a revspec is not a revision | `EngineSessionSnapshot::identity()` now names the pinned OIDs; `headless_snapshot_identity_names_the_pinned_oids_not_the_mutable_revision_names` |
| The CLI built manifests through `fd-git` directly, creating a second analysis path beside the engine | there was no shared headless entry point | `fd_analysis::open_snapshot`; the CLI calls it, and the dependency-direction test enforces `bin -> {fd-core, fd-git, fd-analysis}` |
| The engine carried its own byte-level copy of the language table extraction, so it could drift from `fd-git`'s | two implementations of one rule | one public `fd_git::manifest::language_for_path_bytes`; `language_for_path_bytes_matches_the_core_table_on_raw_bytes` |
| A selection whose path left the manifest was dropped silently on reload | the UI kept a view for a file the active manifest no longer contains | `a_selection_that_leaves_the_manifest_is_reported_not_silently_dropped` |
| The guardrail tables banned exactly what `fd-flow` is: `fd-grammars` as its only non-core edge and `tree_sitter` in its source | the tables were written before the crate existed, from the words of the graph instead of the crate's job | `dependency_direction_matches_the_documented_graph` allows `fd-flow -> fd-grammars`, and the no-I/O table is per-member: `fd-core` stays contracts-only (no parser, no Git) while `fd-flow` bans real I/O only — in-process parsing over supplied bytes is what "pure" means |
| A delegated implementation arrived with double-encoded UTF-8: em-dashes and a union sign in comments rendered as Windows-1252 garbage that compiled, linted, and read as nonsense | the delegating toolchain wrote UTF-8 bytes through a Windows-1252 codec; the corruption is invisible in a normal review because it only shows in a byte-level scan | `rust_files_carry_no_double_encoded_utf8` bans the CP1252 rendering pair (a lead byte followed by a continuation character) in every `.rs` file in the working tree under `crates/` and `bin/`; deliberate non-ASCII stays allowed because the detection needs the pair, and a planted mojibake file fails the test (verified) |
| Local flow analysis could read worktree bytes that changed after the manifest captured its fingerprint, mixing two different questions in one report | `FlowEntry` dropped `LocalFileChange::fingerprint`, so the worktree read side had no expected state to compare against | `FlowFailureReason::Stale`; local entries carry their manifest fingerprint into analysis, freshness is checked before any manifest shortcut (including binary and deleted entries), and `a_local_file_changed_after_open_fails_as_stale`, `an_mtime_only_touch_after_open_fails_as_stale`, `a_stale_binary_file_is_not_reported_from_the_old_manifest`, and `a_deleted_local_file_that_reappears_after_open_fails_as_stale` require terminal stale failures with no `FlowReady` |
| Flow analysis had byte and visit budgets but no wall-clock bound, so a pathological but size-bounded input could run indefinitely | the engine had no clock for the analysis command | private cooperative 30-second deadline checked between files and sides; `an_expired_deadline_stops_flow_analysis_before_publishing_a_report`, `deadline_is_checked_after_a_completed_side`, and `deadline_is_checked_before_the_next_manifest_entry` drive the same analysis path through an injected clock and require terminal truncation, never a report |
| S10b2A shipped docs its own tests contradicted and a guardrail that could not fail: ADR 0009, `AGENTS.md`, and the `Skipped` rustdoc said an absent side is never `Skipped` while `binary_files_are_skipped_with_a_notice` and `unsupported_languages_are_skipped_with_a_notice` asserted absent old sides ARE `Skipped`; and the rename test's only node-path assertion iterated an empty `nodes` list | exact-blob rename detection makes a renamed entry's two sides byte-identical, so its projection is empty and the loop body never ran (a projection that reused the entry path would still pass); the doc sentence was copied from the plan's shorthand instead of the code's actual `RevisionSuppression` reason set | ADR 0009/AGENTS.md/rustdoc reworded ("absence is never a suppression reason"); `an_exact_blob_rename_carries_old_path_and_no_flow_evidence` and `a_local_rename_carries_old_path_and_analyzes_both_sides` assert the empty evidence as the invariant it is; `projection_tests::a_renamed_old_side_projects_the_rename_source_path_and_node_order` proves old-side nodes carry the rename-source path on a synthetic non-empty result; `a_partially_parsed_rename_names_the_rename_source_on_the_old_side` pins the old side's rename-source path end to end through the partial-parse warnings; `absent_sides_are_analyzed_with_present_false` also asserts the absent side's empty projection; `partially_parsed_old_and_new_sides_each_emit_one_exact_warning` and the exact-text assertions pin the notice. Production behavior is unchanged by this row, so these pin claims no earlier test could observe rather than close a behavior regression; every new assertion was mutated and observed to fail |
| A direct alias of `__all__` (`alias = __all__`) was not treated as mutable access to that list, so `alias.clear()` left a stale literal export list claimable by a later star import | alias creation did not affect the `__all__` state machine | Direct module-top-level `__all__` aliases (including modulo comments/parentheses and walrus aliases) taint the module's `__all__` state for the rest of extraction; `all_aliases_permanently_poison_the_module_export_list` and `an_all_alias_poisons_a_star_lookup_after_the_list_is_emptied` pin the unit and cross-file behavior |
| A walrus binding was flattened to its bound name, so `(f := lambda: 1)` or `(f := existing_callable)` became an opaque binding and callable candidates were lost | walrus collection discarded the value node and did not preserve evaluation order | walrus collection feeds the normal value-binding path in evaluation order, while conditional bindings remain opaque; `walrus_values_keep_the_binding_live_at_module_scope`, `walrus_values_in_nested_evaluation_positions_keep_their_values`, `walrus_order_and_scopes_are_preserved`, and `a_walrus_bound_import_resolves_as_an_export_binding` pin exact ownership/identity behavior |
| Chained assignment parsed the outer `__all__` target against the nested assignment node rather than the terminal literal, so `__all__ = f = ['g']` poisoned the list despite a knowable literal | chained assignment handling reused the outer RHS instead of walking to the terminal value | `python_terminal_assignment_value` resolves the terminal assignment value for simple chained identifiers, while a pattern containing `__all__` poisons the export list, because it receives only one unpacked element; `chained_all_assignments_use_the_terminal_literal`, `all_in_a_destructuring_pattern_is_unresolved`, and `a_literal_chained_all_assignment_keeps_a_star_binding_searchable` pin the fix |
| Comments inside parenthesized `__all__` receivers made `( \n # comment \n __all__ )[0] = value` unrecognized, leaving the literal export list intact | `is_all_identifier` counted a comment as the single parenthesized child | `python_unwrap_parenthesized` ignores comments and requires exactly one significant child; `comments_do_not_defeat_parenthesized_all_receivers` and `a_commented_parenthesized_all_subscript_poisons_a_star_lookup` pin the result |
| The local manifest read worktree content and captured the fingerprint *afterwards*, so a change in between could pair the entry's status/binary metadata (old bytes) with a fingerprint of the new state; the analysis-time freshness check would then pass while analyzing mismatched bytes | `inspect_worktree` and `fingerprint` were separate unbracketed steps in the entry loop of `local_manifest` | `read_worktree_entry_bracketed` brackets every worktree read with before/after fingerprints that must agree, retries a bounded 3 times (dropping the failed attempt's notices), and fails the build closed with a typed `GitError::Git` naming the path; the `fingerprint` closure is the deterministic test seam, so `bracket_tests::a_persistently_changing_entry_fails_closed_after_bounded_attempts` (red without the bracket), `a_transient_change_is_retried_and_then_succeeds`, and `an_agreeing_bracket_returns_the_entry_and_the_post_read_fingerprint` pin the retry/fail-closed logic, and `manifest_fingerprints_bracket_their_content_read_and_stay_fresh_after_build` pins that every built entry is fresh immediately after the build |
| `execution_impact` accepted a resolution from another side or path without checking, so a mismatched pairing silently produced an incomplete report (empty impact for a non-empty changed set) instead of failing | the public API took `result` and `resolution` independently, so the "never crosses sides" guarantee rested on the caller pairing them correctly rather than being checked | side/path validation of the resolution's own identity and every referenced node (site, caller, callee, candidates) before the walk, returning the typed `ImpactError::MismatchedInputs`; the engine maps it to a defensive terminal `Read` (unreachable by construction, same pattern as the projection's missing-node failure); `a_resolution_from_the_other_side_is_a_typed_mismatch_not_a_report`, `a_resolution_from_another_path_is_a_typed_mismatch_not_a_report`, `an_empty_resolution_from_the_other_side_is_a_typed_mismatch`, and `a_wrong_caller_or_candidate_alone_is_a_typed_mismatch` pin each link (red without the validation: the mismatch tests return the silent empty-impact `Ok`) |

| Cross-file resolution (S11B) could lie four ways: claiming a sole candidate found through one import branch while another branch was unsearchable; following a star re-export past an explicit non-callable export of the same name; projecting a dependency node under the importer's path (or dropping it); and pairing graph resolutions across sides/unknown modules into a silently incomplete impact report | candidate uniqueness was computed per-branch with no completeness poison; `ExportBinding` recorded only callable exports, so non-callable explicit names could not shadow stars; the projection cataloged only the changed file's own result; `execution_impact` validated exactly one path | imported candidates are unioned with same-file candidates and any incomplete matching import poisons uniqueness to `Unresolved` with no edge (`an_incomplete_import_poisons_a_unique_local_candidate`, red if poisoning is removed); `fd-flow` records `explicit_export_names` for every runtime export and lookup checks occupancy before stars (`explicit_exports_shadow_star_reexports_including_non_callable_ones`, `explicit_export_names_include_non_callable_and_namespace_exports`); the projection catalogs the whole same-side graph so external nodes carry their own path (`flow_json_carries_cross_file_evidence_at_schema_version_1`, `a_changed_dependency_impacts_its_importer_across_files`); `execution_impact_graph` requires exact module coverage, own-module sites/callers, and graph-member callees/candidates (`graph_impact_rejects_cross_side_and_unknown_external_pairings`), while the strict single-file wrapper and its F5 tests are unchanged |

| Python cross-file resolution (S11C) could lie five ways: a star import claiming a name excluded by `__all__` (or a private name with no `__all__`); a submodule file shadowing the package attribute CPython would bind (or the reverse); a later non-callable rebinding leaving an earlier `def` claimable; a `pkg.py` changed seed shadowing `pkg/__init__.py` against probe order; and an absolute external miss (e.g. `os`) either spamming notices or failing to poison a same-named local candidate | the generic TS lookup (explicit-shadows-star, `default` rules, slash-specifier candidates) does not model Python namespace execution, `__all__` gating, or package/submodule precedence | Python lookup is last-binding-wins over ordered providers including `Opaque` occupancy (`a_python_class_binding_and_rebinding_shadow_star_candidates`, `a_later_non_callable_rebinding_shadows_an_earlier_function`); star eligibility checks the source's literal `__all__`/public bound names and poisons on unresolved `__all__` (`python_star_imports_honor_all_then_public_names`, `python_star_import_empty_all_binds_nothing_and_dynamic_all_poisons`); package attribute wins over the submodule terminal and namespace packages resolve via the loader's silent joined fallback (`a_package_attribute_wins_over_a_same_named_submodule`, `a_namespace_package_submodule_loads_without_an_init_file`, `a_package_init_reexport_resolves_through_to_the_implementation`); package-first probing beats a later seed (`a_python_package_wins_over_a_same_named_module_file`); absolute misses are quiet yet poison (`a_missing_relative_python_import_notices_but_absolute_does_not`, `a_missing_absolute_python_import_poisons_a_local_candidate`) |

| The rule keeping local handoff notes (`HANDOFF.md`: repo paths, PR numbers, session state) out of public history was a single untested `.gitignore` line; removing or weakening it, or adding a re-including negation, would silently let local state into a stray `git add -A` and public history | the ignore rule had no automated check pinning it; the guardrail suite verified code boundaries but not the ignore rule | `the_local_handoff_file_is_git_ignored` (fd-core architecture suite) runs `git check-ignore HANDOFF.md` and requires success, so any weakening of the rule fails the build; `git check-ignore` evaluates the path whether or not the file exists, so it also holds in a checkout where the ignored file was never committed (red if the rule is removed) |

## Rules

- Every fix for a correctness lie (not a style problem) gets a regression test
  that fails without the fix. A test that passes on the broken code is not a
  guardrail; verify by reverting the fix and watching the test fail.
- New workspace crates are discovered by `cargo metadata` in
  `crates/fd-core/tests/architecture.rs` and must then appear in
  `ALLOWED_DEPENDENCIES` with an explicit edge set; the no-I/O table gets a row
  from the crate's *job*: a pure parser needs its parser, a contracts crate
  names no library at all. A crate that has no entry fails the build with
  "not in ALLOWED_DEPENDENCIES", not a silent skip.
- The exact strings in `ALLOWED_DEPENDENCIES` are resolved package names, not
  manifest keys. Cargo reports a renamed edge's real package name, so an alias
  cannot make `fd-ui` look like `fd-core`.
- Hash collections are banned in production code because every iteration order
  that reaches output must be sorted. The source scan has no `#[allow]` escape
  hatch; if a cache is ever genuinely needed, the check must be converted to
  look at whether its iteration can reach output, with a test proving it cannot.
- `fd-core` stays contracts-only and `fd-git`/`fd-analysis` never spawn a
  process; the architectural tests scan production `src/` for both. The scan is
  heuristic and does not parse string literals, so a forbidden symbol inside a
  string is still reported.
- Tracked Rust files must not carry double-encoded UTF-8. Delegated writes
  are ASCII-only; where a legitimate non-ASCII character is wanted, write it
  as a real character, never as the Windows-1252 rendering of its bytes. The
  check scans `crates/**` and `bin/**` for the lead-plus-continuation pair,
  so it is exact for the defect and blind to correct text. Its reach is the
  E2/C2/C3 lead bytes against the 27 defined CP1252 continuations: that covers
  the punctuation class the incident produced and stays false-positive-free,
  while other UTF-8 lead bytes (CJK, emoji) and C3 continuations in 0xA0..=0xBF
  are deliberately not detected. A passing build means no pair, not full
  Unicode coverage.
- Wall-clock cancellation is cooperative. The flow deadline is checked only
  between bounded work units (manifest entries and sides); Tree-sitter and one
  impact-walk step are never interrupted. A deadline expiry is a terminal
  failure carrying the reason, never a partial report.
