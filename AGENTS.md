# AGENTS.md

Single source of truth for humans and coding agents working on this repository.
No other agent-instruction file (`CLAUDE.md`, `.cursorrules`, ...) may exist; tool
overrides, if ever needed, must reference this file. Never add secrets, personal
paths, or private URLs here: this repository is public.

## Current state (verify before assuming)

Public Rust workspace for `callpane` (binary) that answers "what changed, and how
might it affect execution flow?" from exact Git revisions. Today the workspace
contains `fd-core` (immutable contracts), `fd-git` (repo-open hygiene, byte-safe
worktree reads, imara-diff line diffing, changed-range contracts, deterministic
committed-range and local manifests), and `fd-grammars` (structural grammar
registry for TS/JSX/JS/Python/Rust/Go), plus two CI workflows (`guardrails` and
`ci`). The headless CLI supports bare local reading, `A..B` and single-revision
ranges, `list`, `print`, and `doctor`; `pr` is an explicit unimplemented error
until its own slice lands. The `fd-analysis` engine is being built next.

## Exact commands

| Task | Command |
| --- | --- |
| Verify lockfile | `cargo metadata --locked --format-version 1` |
| Format check | `cargo fmt --all --check` |
| Lint | `cargo clippy --workspace --all-targets --locked -- -D warnings` |
| Tests | `cargo test --workspace --locked` |
| Secret scan (local) | `pre-commit run --all-files` or `gitleaks git . --redact` |
| Run the binary | `cargo run -p callpane -- --version` |

Local toolchain must match CI MSRV: Rust **1.100.0** (edition 2024). Do not raise
MSRV and docs separately; change both in the same PR.

## Architecture boundaries

Dependency direction is enforced by review, not by tooling yet:

```
bin/callpane -> fd-analysis -> { fd-git, fd-flow }
fd-ui -> fd-core only          (renders immutable snapshots; sends commands)
fd-git, fd-flow -> fd-core
fd-core: contracts only. No Git, filesystem, parsing, UI, or LSP.
fd-flow: pure syntax analysis over supplied bytes. No I/O, network, env, or LSP.
fd-git: Git only. No Tree-sitter, no semantic analysis, no UI.
```

- `EngineUiEvent` lives in `fd-analysis`, never `fd-core` (it carries
  `RevisionAnalysisResult`; putting it in `fd-core` would create a cycle).
- Never hand-edit generated/frozen output directories; treat them as artifacts.
- CLI is a thin dispatcher: target validation, then the engine's own workflow.

## Invariants (non-obvious, load-bearing)

1. Revision endpoints are pinned once per analysis (manifest, source views, and
   flow all reuse the same OIDs). A ref moving mid-analysis is a bug, not a race.
2. Old and new revisions never resolve against each other. Side is part of node ID.
3. Output ordering is deterministic: `BTreeMap`/`BTreeSet` anywhere iteration
   order reaches output; no `HashMap` iteration in results, layout, or statistics.
4. Truth levels are exact: `PossibleCall` (unique syntax candidate), `SemanticCall`
   (resolver-verified, later phase), `RuntimeExecution` (observed, never claimed by
   static analysis). `Ambiguous` = several candidates; `Unresolved` = intentionally
   not resolved. Neither may fan out edges to all candidates; both stay visible.
5. Invalid UTF-8 is never lossy-converted before diffing or parsing (it changes
   byte offsets). Display lossiness carries an explicit notice.
6. Budgets are contract, not tuning knobs: worktree/diff 4 MB, total revision bytes
   16 MB, parser file 1 MB, parser request 16 MB, recursion depth 2048.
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
- Don't follow symlinks or substitute HEAD/index bytes after a worktree read failure /
  Instead report the outcome / Because silently showing other bytes is a correctness lie.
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