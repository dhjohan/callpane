# AGENTS.md

Single source of truth for humans and coding agents working on this repository.
No other agent-instruction file (`CLAUDE.md`, `.cursorrules`, ...) may exist; tool
overrides, if ever needed, must reference this file. Never add secrets, personal
paths, or private URLs here: this repository is public.

`ARCHITECTURE.md` is the public technical tour (tech stack and exact versions,
layout, coding conventions, wire schema, invariants, do-not-touch rules). This
file remains the binding rules; that file never overrides it.

## Current state (verify before assuming)

Public Rust workspace for `callpane` (binary) that answers "what changed, and how
might it affect execution flow?" from exact Git revisions. Today the workspace
contains `fd-core` (immutable contracts), `fd-git` (repo-open hygiene, byte-safe
worktree reads, imara-diff line diffing, changed-range contracts, deterministic
committed-range and local manifests), `fd-analysis` (the engine: bounded command
channel, generation-scoped events, pinned-revision source views), and
`fd-grammars` (structural grammar registry for TS/JSX/JS/Python/Rust/Go), plus two
CI workflows (`guardrails` and `ci`). Command bursts coalesce per kind at the
kind's first slot with the latest payload; an older-generation `Open`/`Reload`
is ignored, and a stale `AnalyzeFlow` still analyzes the current session with
its events and report stamped with the session's generation. The headless CLI
supports bare local
reading, `A..B` and single-revision ranges, `list`, `print`, and `doctor`; `pr` is
an explicit unimplemented error until its own slice lands. Local targets can also
select their base and untracked policy explicitly (`--base <revision>`,
`--no-untracked`); those flags reach the engine verbatim, so a local target the
CLI can express is a local target the analysis answers. The CLI reaches manifests
only through `fd_analysis::open_snapshot` and flow analysis only through
`fd_analysis::headless::analyze_flow_headless`, so there is exactly one analysis path.
`fd-flow` holds the pure syntax analysis for all six analyzable families, and
`fd-analysis` resolves its call sites to callables with the exact truth levels
and reports which callables' execution flow the diff may change. For
TypeScript/JavaScript and Python, resolution runs over a per-side module
graph (`fd_analysis::module_graph`, ADR 0010): changed files seed each side,
import and re-export targets reachable from them are loaded once (pinned-OID
committed reads; bracketed worktree reads locally), and direct calls union
same-file and imported candidates -- several distinct candidates stay
`Ambiguous`, and an import that cannot be fully searched poisons uniqueness
instead of claiming a possibly wrong edge. Rust/Go cross-file resolution
lands in later S11 slices. The engine's
`AnalyzeFlow` command runs the whole analysis under a private cooperative
30-second flow deadline; local worktree entries are re-fingerprinted before
analysis and the analysis read itself is bracketed by agreeing before/after
fingerprints (bounded retries, then a typed `Stale`), so a file whose presence,
length, or mtime changed after `Open` or during the read fails as stale rather
than being mixed with the old manifest, and the local manifest brackets each
worktree read the same way (bounded retries, then a typed build error) so an
entry changing mid-build fails closed instead of pairing old metadata with new
bytes. Gitlink (submodule) entries are
a distinct non-analyzable class: a mode-`160000` tree entry names a commit in
another repository (whose object may not exist in this object database), so both
manifest flavors record it as `submodule` and never read, hash, or sniff it, and
the engine skips both sides as `unsupportedTarget` with a notice rather than
failing the whole analysis. Each analyzed side also
carries a code-free projection (`SideProjection`; ADR 0009): the nodes referenced
by the raw `changed`/`impacted`/`boundaries` evidence, sorted in `NodeId` order,
with evidence expressed as per-side indices; raw evidence stays authoritative.
`FileImpact::old_path` preserves rename sources, and an absent side is analyzed
with `present: false` (absence is never a suppression reason; a side is skipped
only for a stated one). The headless driver `fd_analysis::headless::analyze_flow_headless`
(S10b3, ADR 0009) runs one worker per read -- `Open { generation: 0 }` then
`AnalyzeFlow`, exactly one `SessionOpened` then one terminal event, progress
ignored, a private 120-second-per-phase wait, and worker shutdown on every
return path; a failure carries no snapshot and no partial report. The
`callpane flow` command (S10b4) renders that driver's read through one
CLI-owned DTO (`flow_output.rs`): text and JSON share it, every path carries
`path`/`pathHex`/`pathIsLossy`, counts are CLI-computed, exit 0 includes
skipped/partial sides, exit 1 (no stdout on the primary error path) covers
open/flow/engine failures, and the CLI never builds a manifest itself. Every CLI
output path (version/help, manifest, doctor, flow) writes stdout through a
checked write and flush, so a closed pipe is a typed exit-1 error rather than
a panic; manifest text and JSON both render recorded notices and the
`path`/`pathHex`/`pathIsLossy` (plus `oldPath` trio) identity fields. Content
hashing lands with the cache slice. Binding/constructor modelling and the
Rust/Go cross-file slices are next.

Dependency direction and the workspace's architectural rules are now enforced by
tests, not only by review: `crates/fd-core/tests/architecture.rs` (workspace
rules) and `crates/fd-analysis/tests/architecture.rs` (engine rules). The error
catalogue and the guardrail that closes each past error live in
`docs/guardrails.md`.

## Exact commands

| Task | Command |
| --- | --- |
| Verify lockfile | `cargo metadata --locked --format-version 1` |
| Format check | `cargo fmt --all --check` |
| Lint | `cargo clippy --workspace --all-targets --locked -- -D warnings` |
| Tests | `cargo test --workspace --locked` |
| Guardrail suites (architecture rules) | `cargo test -p fd-core --test architecture --locked` and `cargo test -p fd-analysis --test architecture --locked` |
| Secret scan (local) | `pre-commit run --all-files` or `gitleaks git . --redact` |
| Run the binary | `cargo run -p callpane -- --version` |

Local toolchain must match CI MSRV: Rust **1.100.0** (edition 2024). Do not raise
MSRV and docs separately; change both in the same PR.

Production code may not panic, `unwrap`, `expect`, `todo`, `unimplemented!`, or
discard a result with `let _ =`: every `src/lib.rs` and the CLI's `main.rs` deny
those lints at crate level, and `clippy.toml` exempts `#[cfg(test)]` code, where
a panic is the right outcome. Integration tests are separate crates and are not
covered by those attributes.

## Architecture boundaries

Dependency direction is enforced by tooling (`dependency_direction_matches_the_documented_graph`,
which reads `cargo metadata` for members, renamed dependencies, and every dependency kind):

```
bin/callpane -> fd-analysis            (manifest: open_snapshot; flow: analyze_flow_headless)
bin/callpane -> fd-git                 (discovery, typed errors, render DTOs)
bin/callpane -> fd-core
bin/callpane -> fd-ui -> fd-core
fd-ui -> fd-core only          (renders immutable snapshots; sends commands)
fd-git, fd-grammars -> fd-core
fd-flow -> { fd-core, fd-grammars }
fd-analysis -> { fd-core, fd-git, fd-flow }
fd-core: contracts only. No Git, filesystem, parsing, UI, or LSP.
fd-flow: pure syntax analysis over supplied bytes. No I/O, network, env, or LSP
(in-process tree-sitter parsing is what "pure" means here).
fd-git: Git only. No Tree-sitter, no semantic analysis, no UI.
```

`bin/callpane` must never depend on `fd-flow`: flow analysis is reached through
the engine, so there is exactly one analysis path. Its direct `fd-git` edge is
for repository discovery, typed errors, and manifest DTOs to render; it must
never build a manifest itself.

- `EngineUiEvent` lives in `fd-analysis`, never `fd-core` (it carries
  `RevisionAnalysisResult`; putting it in `fd-core` would create a cycle).
- Never hand-edit generated/frozen output directories; treat them as artifacts.
- CLI is a thin dispatcher: target validation, then the engine's own workflow
  (`fd_analysis::open_snapshot` for manifests, `analyze_flow_headless` for
  flow). No command may build a manifest itself.

## Invariants (non-obvious, load-bearing)

1. Revision endpoints are pinned once per analysis (manifest, source views, and
   flow all reuse the same OIDs). A ref moving mid-analysis is a bug, not a race.
2. Old and new revisions never resolve against each other. Side is part of node ID.
3. Output ordering is deterministic: `BTreeMap`/`BTreeSet` anywhere iteration order
   reaches results, layout, or statistics. Hash collections are banned in
   production code entirely (`production_code_never_iterates_a_hash_collection`),
   because "does not reach output" is a claim that decays as code changes.
4. Truth levels are exact: `PossibleCall` (unique syntax candidate), `SemanticCall`
   (resolver-verified, later phase), `RuntimeExecution` (observed, never claimed by
   static analysis). `Ambiguous` = several candidates; `Unresolved` = intentionally
   not resolved. Neither may fan out edges to all candidates; both stay visible.
5. Invalid UTF-8 is never lossy-converted before diffing or parsing (it changes
   byte offsets). Display lossiness carries an explicit notice.
6. Budgets are contract, not tuning knobs: worktree/diff 4 MB, total revision bytes
   16 MB, parser file 1 MB, parser request 16 MB, recursion depth 2048 (bounded in
   every recursive walker, not only the main tree traversal), and a
   private 30-second cooperative flow-analysis deadline. Deadline checks run
   only between bounded work units (files and sides), never inside Tree-sitter
   or an individual impact-walk step. The engine worker itself runs on a 16 MiB
   stack (see `WORKER_STACK_SIZE`): a depth-capped recursion still needs a few
   megabytes in a debug build, which the default spawned-thread stack lacks.
7. Serialized enums are camelCase, including notice levels; golden JSON locks this.

## Hard prohibitions (Don't / Instead / Because)

- Don't blindly `git add -A` / Instead stage named paths after `git status` / Because
  scratch files, logs, and local agent configs leak into public history.
- Don't commit to `main`, `--no-verify`, `--force`, or amend pushed commits / Instead
  use a focused branch per task / Because history is public and protected.
- Don't weaken tests, skip lint, or hide errors to make CI green / Instead fix the
  root cause / Because green-but-wrong is the failure mode this repo exists to avoid.
- Don't use `unwrap`/`expect`/silent `let _ =` in `src/` (tests excepted) / Instead
  propagate a typed error / Because every analysis failure must be a visible notice.
- Don't re-resolve a revision name during an analysis (HEAD, a branch, a range
  endpoint) / Instead read the OID the manifest pinned once / Because a ref moving
  mid-analysis is a bug, not a race.
- Don't drop a semantic field of a `DiffTarget` when building its manifest /
  Instead forward every field / Because an identity the analysis ignores is a label.
- Don't let production code iterate a hash collection / Instead use
  `BTreeMap`/`BTreeSet` / Because output, layout, and statistics must be deterministic.
- Don't write non-ASCII text into tracked Rust source through automated tooling
  / Instead write ASCII-only (deliberate non-ASCII is written as a real
  character, never as the Windows-1252 rendering of its bytes) / Because a
  double-encoded sequence compiles, lints, and reads as garbage, and only a
  byte-level scan catches it (`rust_files_carry_no_double_encoded_utf8` covers
  `.rs` files under `crates/` and `bin/`).
- Don't block a caller on a bounded queue / Instead bound the wait and report the
  drop / Because an unbounded wait turns a dropped command into a hang.
- Don't build a manifest outside the engine / Instead call
  `fd_analysis::open_snapshot` / Because a second analysis path can disagree with the
  session it claims to be.
- Don't reuse one event type for two different outcomes (an open failure is not a
  failed selection) / Instead add a variant that names the outcome / Because the UI
  can only report what the event type says.
- Don't follow symlinks or substitute HEAD/index bytes after a worktree read failure /
  Instead report the outcome / Because silently showing other bytes is a correctness lie.
- Don't analyze a local side whose worktree fingerprint no longer matches the
  manifest / Instead fail with `FlowFailureReason::Stale` and require a reopen /
  Because combining a manifest with different worktree bytes is a correctness lie.
- Don't publish partial analysis results when a budget or wall-clock deadline expires /
  Instead emit a terminal `FlowFailed` carrying the truncation reason / Because a
  partial graph presented as a complete answer is a correctness lie.
- Don't run external processes or trust repo-local Git config when opening a repo
  (filter drivers can execute commands) / Instead disable external filters and treat
  hostile configs as an error / Because opening an untrusted repo must not execute code.
- Don't add a dependency without registry, maintainer, license (Apache-2.0 compatible),
  and MSRV checks in the PR description / Instead use what the workspace already has.
- Don't put plausible-looking fake secrets in fixtures / Instead use obviously inert
  placeholders / Because secret scanning blocks merges and alerts maintainers.

## Git & PR rules

- One branch per plan step or sub-step: `chore/`, `ci/`, `docs/`, `feat/`, `fix/`, `sec/`.
- Each PR is one coherent concern of roughly 300-600 changed lines; larger work is
  split into lettered sub-PRs (1A/1B/1C/...) tracked in the plan.
- Conventional Commits, one coherent concern per commit, public-ready messages.
- Inspect `git status` and `git diff --staged` before every commit.
- Fast-forward only; delete branches after merge.
- Every PR passes the Definition of Done below and includes focused regression tests.

## Definition of Done

A change is done only when all verification commands above run clean, their real
output is pasted in the PR, CI is green, and docs/AGENTS.md were updated for any
behavior, command, or boundary change. "It should work" is not verification.

A fix for a correctness lie also carries the guardrail that closes it: a clippy
restriction lint, an architectural test, or a regression test that fails without
the fix (verified by reverting the fix). Record the entry in `docs/guardrails.md`.