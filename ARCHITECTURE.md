# ARCHITECTURE

This file describes how the repository is built, what it guarantees, and what
must not be changed casually. `AGENTS.md` remains the binding source of truth
for rules and invariants; this file is the technical tour of the same design.
Everything here is verified against the working tree — verify before trusting:
`cargo metadata --locked --format-version 1`, `cargo fmt --all --check`,
`cargo clippy --workspace --all-targets --locked -- -D warnings`, and
`cargo test --workspace --locked` are the ground truth.

## What the project is

`callpane` is a headless, conservative, deterministic static-analysis tool that
answers **"what changed, and how might it affect execution flow?"** from exact
Git revisions. It is a Rust workspace with a thin CLI (`bin/callpane`) and five
library crates. It never claims verified runtime execution: every call it
reports is tagged `PossibleCall` (an exact one-candidate syntax rule),
`Ambiguous`, or `Unresolved` (ADR 0003). There is exactly one analysis path:
the CLI reaches manifests through `fd_analysis::open_snapshot` and flow
analysis through `fd_analysis::headless::analyze_flow_headless` — it never
builds a manifest or resolves a call itself. Command bursts coalesce per kind
at the kind's first slot with the latest payload; an older-generation
`Open`/`Reload` is ignored, and a stale `AnalyzeFlow` still analyzes the current
session with its events and report stamped with the session's generation. Every
CLI output path (version/help, manifest, doctor, flow) writes stdout through a
checked write and flush, so a closed pipe is a typed exit-1 error rather than a
panic; manifest text and JSON both render recorded notices and the
`path`/`pathHex`/`pathIsLossy` (plus `oldPath` trio) identity fields. Gitlink
(submodule) entries are a distinct non-analyzable class: a mode-`160000` tree
entry names a commit in another repository, so both manifest flavors record it
as `submodule` and never read, hash, or sniff it, and the engine skips both
sides as `unsupportedTarget` with a notice rather than failing the whole
analysis.

## Tech stack

| Layer | Choice |
| --- | --- |
| Language | Rust **1.100.0** (edition 2024, `rust-toolchain.toml`); MSRV enforced in CI |
| Package manager | Cargo workspace, `Cargo.lock` locked (`--locked` everywhere) |
| Git access | `gix` 0.91.0 (pure Rust; **no Git executable is ever run**) |
| Diffing | `imara-diff` 0.2.0 (line-level diffing, UTF-8-aware) |
| Syntax analysis | `tree-sitter` 0.27.3 with per-family grammars |
| Serialization | `serde` 1.0.230 (derive) + `serde_json` 1.0.157 |
| Concurrency | `crossbeam-channel` 0.5.17 (bounded engine command queue) |
| Test fixtures | `tempfile` 3.27.0 (dev-dependency) |
| CI | GitHub Actions (`ci` + `guardrails` workflows), gitleaks, actionlint, cargo-audit 0.23.0 |
| License | Apache-2.0 (workspace-wide) |

### Exact dependency versions

All pinned with `=` in their `Cargo.toml` files; Cargo.lock carries the full
transitive set (181 packages). Workspace crates are path dependencies.

| Crate | Version | Used by |
| --- | --- | --- |
| `fd-core` (workspace crate) | 0.1.0 | all crates (contracts only) |
| `fd-grammars` (workspace crate) | 0.1.0 | `fd-flow` |
| `fd-flow` (workspace crate) | 0.1.0 | `fd-analysis` |
| `fd-git` (workspace crate) | 0.1.0 | `fd-analysis`, `bin/callpane` |
| `fd-analysis` (workspace crate) | 0.1.0 | `bin/callpane` |
| `callpane` bin | 0.1.0 | — |
| `serde` | =1.0.230 | `fd-core`, `bin/callpane` |
| `serde_json` | =1.0.157 | `fd-core` (dev), `bin/callpane` |
| `gix` | =0.91.0 | `fd-git`, `fd-analysis` |
| `imara-diff` | =0.2.0 | `fd-git` |
| `crossbeam-channel` | =0.5.17 | `fd-analysis` |
| `tree-sitter` | =0.27.3 | `fd-grammars`, `fd-flow` |
| `tree-sitter-typescript` | =0.23.2 | `fd-grammars` / `fd-flow` (TS/TSX) |
| `tree-sitter-javascript` | =0.25.0 | `fd-grammars` / `fd-flow` (JS/JSX) |
| `tree-sitter-python` | =0.25.0 | `fd-grammars` / `fd-flow` |
| `tree-sitter-rust` | =0.24.2 | `fd-grammars` / `fd-flow` |
| `tree-sitter-go` | =0.25.0 | `fd-grammars` / `fd-flow` |
| `tempfile` | =3.27.0 | dev-dependencies (all crates) |

## Repository layout

```text
.
├── AGENTS.md               # Binding rules for humans and agents (source of truth)
├── ARCHITECTURE.md          # This file
├── HANDOFF.md              # Local, git-ignored handoff notes (never public)
├── PLAN.md                 # Local, git-ignored implementation plan (never public)
├── README.md, LICENSE, SECURITY.md
├── Cargo.toml               # Workspace root (members, lints, MSRV, profiles)
├── Cargo.lock               # Locked; never hand-edit
├── clippy.toml              # Test-code exemptions for the restriction lints
├── rust-toolchain.toml      # channel 1.100.0, rustfmt + clippy
├── .gitignore, .repomixignore, .gitattributes, .pre-commit-config.yaml
├── .github/
│   ├── CODEOWNERS, dependabot.yml, PULL_REQUEST_TEMPLATE.md
│   └── workflows/{ci.yml, guardrails.yml}   # Pinned action SHAs; never mutable tags
├── bin/callpane/
│   ├── Cargo.toml
│   ├── src/main.rs          # Thin dispatcher: hand-rolled parsing, 1-process run
│   ├── src/output.rs        # list/print/doctor DTOs (render)
│   ├── src/flow_output.rs   # flow command DTO + text/JSON rendering
│   └── tests/{cli.rs, flow_cli.rs, smoke.rs}
├── crates/
│   ├── fd-core/             # Contracts only. No I/O, no parsing, no Git, no UI
│   │   ├── src/lib.rs       # Identity, revisions, language table, ranges
│   │   └── tests/{architecture.rs, contracts.rs}
│   ├── fd-grammars/         # Grammar registry (default-features gate)
│   │   ├── src/lib.rs       # tree-sitter parser for the six grammar families
│   │   └── tests/grammar_spike.rs
│   ├── fd-git/              # Git access only. No parsing, no semantic analysis
│   │   ├── src/lib.rs       # RepoContext (path-only), GitError, worktree reads
│   │   ├── src/manifest.rs  # Committed-range + local manifests (fingerprinted)
│   │   ├── src/local.rs     # Local worktree manifest (TOCTOU-bracketed)
│   │   ├── src/diff.rs      # imara-diff line diffing
│   │   ├── src/ranges.rs    # Changed-range contracts (16 MB budget)
│   │   └── tests/*.rs       # Repo hygiene, adversarial config, manifests, diff
│   ├── fd-flow/             # Pure syntax analysis over supplied bytes. No I/O
│   │   ├── src/lib.rs       # All six families: extract / imports / exports / AST walker
│   │   └── tests/*.rs       # Extraction, TS/Python import-export metadata
│   └── fd-analysis/         # The engine: worker, events, resolution, impact, projection
│       ├── src/lib.rs       # Engine core, open_snapshot, AnalyzeFlow, deadlines
│       ├── src/flow.rs      # Resolution tier: resolve_file, call_graph, TruthLevel
│       ├── src/module_graph.rs  # Per-side import/export graph (TS/JS + Python)
│       ├── src/projection.rs    # SideProjection (raw → code-free wire shape)
│       ├── src/headless.rs      # analyze_flow_headless driver (ADR 0009)
│       └── tests/*.rs           # Engine, resolution, cross-file, impact, headless
├── docs/
│   ├── guardrails.md        # Error catalogue (the guardrail ledger)
│   └── adr/0001 … 0010      # ADR 0004 is reserved (intentionally unused)
└── .pre-commit-config.yaml  # gitleaks, pre-commit-hooks (pinned tags)
```

## Dependency direction (enforced by tests)

```text
bin/callpane ──> fd-analysis            (manifest: open_snapshot; flow: analyze_flow_headless)
bin/callpane ──> fd-git                 (discovery, typed errors, render DTOs)
bin/callpane ──> fd-core
bin/callpane ──> fd-ui -> fd-core        (fd-ui is documented, does NOT exist yet)
fd-ui -> fd-core                          (renders immutable snapshots; sends commands)
fd-git, fd-grammars -> fd-core
fd-flow -> { fd-core, fd-grammars }
fd-analysis -> { fd-core, fd-git, fd-flow }
fd-core: contracts only. No Git, filesystem, parsing, UI, or LSP.
fd-flow: pure syntax analysis. No I/O, network, env, or LSP.
fd-git: Git only. No Tree-sitter, no semantic analysis, no UI.
```

`bin/callpane` must never depend on `fd-flow` (no second analysis path). The
dependency rules are read from `cargo metadata` (`--no-deps --offline`) and
enforced in `crates/fd-core/tests/architecture.rs` (workspace rules) and
`crates/fd-analysis/tests/architecture.rs` (engine rules) — with renamed
dependencies, every dependency kind, and unlisted-member discovery.

## Coding conventions

- **Rust `1.100.0`, edition 2024**, MSRV enforced in CI (`rust-version` in the
  workspace `Cargo.toml`). Do not raise MSRV and docs separately.
- **Std-only CLI parsing** (hand-rolled, no clap). Global lints are workspace
  `[workspace.lints]`; every crate also carries `#![deny(...)]` at the crate
  root and `missing_docs`.
- **Restriction lints, crate-level**: production code may not `unwrap`,
  `expect`, `panic`, `todo`, `unimplemented`, `dbg`, or discard a result with
  `let _ =`. `clippy.toml` exempts `#[cfg(test)]` code, where a panic is the
  right outcome. Tests in `tests/` are separate crates and are not covered by
  those attributes.
- **Deterministic ordering**: `BTreeMap`/`BTreeSet` anywhere iteration order
  reaches output, layout, or statistics. Hash collections are banned in
  production code entirely (`production_code_never_iterates_a_hash_collection`).
- **Serialized enums are camelCase** (including notice levels); the golden JSON
  locks this.
- **ASCII-only source**: tracked `.rs` files are scanned for the CP1252
  lead-byte + continuation-byte pair (double-encoded UTF-8)
  (`rust_files_carry_no_double_encoded_utf8`). Non-ASCII outside `.rs` passes
  the scan; do not write mojibake.
- **Conventional Commits**, one coherent concern per commit, public-ready
  messages. One focused branch per task (`chore/`, `ci/`, `docs/`, `feat/`,
  `fix/`, `sec/`).
- **One analysis path**: the CLI calls `fd_analysis::open_snapshot` for
  manifests and `fd_analysis::headless::analyze_flow_headless` for flow. No
  command may construct a manifest itself; no second code path may appear
  beside the engine.
- **Typed errors everywhere**: every fallible path returns a named error;
  failures are surfaced as notices/events, never as panics.
- **Comments document intent**, not code. Every public item carries a doc
  comment (`missing_docs`).
- **Merges require an independent SHIP review**, ten green CI checks, branch-
  content verification after squash, and updated handoff/status notes.
- **Never hand-edit generated/frozen output directories**; treat them as
  artifacts.
- **No dependencies without verification**: registry presence, not yanked,
  Apache-2.0-compatible license, `rust_version` ≤ 1.100.0, in the PR
  description.

## Database schema

There is **no database** today. The tool reads Git revisions and in-process
tree-sitter syntax trees; nothing is persisted to disk except build output and
the JSON/text renderings of the wire contract. No `.git` state is mutated.
There is no storage engine to describe — the closest thing to a schema is the
output wire contract (`schemaVersion` 1) documented in ADR 0009 and summarized
below.

**Planned (not implemented):** ADR 0008 records BLAKE3 + SQLite in the OS cache
directory (`%LOCALAPPDATA%` / XDG cache), keyed by a full key (repository
identity + exact base/head OIDs/worktree fingerprint + side + path + analysis
options + grammar version + resolver provenance + Git filter config + tool
version). It is **explicitly not built** and no cache identity may be used as a
cache key (or read as state) until it lands.

### Wire contract (schemaVersion 1, ADR 0009)

Top-level fields: `schemaVersion` (numeric 1), `target` (fd-core's structured
`DiffTarget`), `from`/`to` or `base` as pinned **hex OIDs**, `files`, `notices`,
`counts`. `generation` is not serialized. `callpane flow` renders this DTO as
text or JSON (default text).

- Every serialized path carries `path`, `pathHex`, `pathIsLossy` (hex lowercase,
  no `0x`). Renames add `oldPath`/`oldPathHex`/`oldPathIsLossy`.
- An analyzed side serializes as `outcome, present, parseStatus, changed,
  impacted, boundaries, nodes`. A skipped side serializes only `outcome` and
  `suppression`.
- A node always carries `path`, `pathHex`, `pathIsLossy`, `side`, `kind`,
  `callableKind`, `callKind`, `startByte`, `endByte`, `ordinal`, `partial`,
  `name`, `callee`. `name`/`callee`/`callableKind`/`callKind` are explicitly
  `null` when inapplicable.
- Notices are manifest first, then flow, each with `source`, `level`, `message`.
- Counts are computed by the CLI: `fileCount`, `analyzedSides`, `presentSides`,
  `skippedSides`, `partialSides`, `changedCount`, `impactedCount`,
  `boundaryCount`, `noticeCount` (`partialSides` counts analyzed
  `partialParse` sides only).
- Text labels are `<module>`, `<anonymous>`, `<unknown>`; JSON keeps `null`.

Additive optional JSON object fields may stay within version 1. Removing,
renaming, or changing field or evidence-reference semantics requires a new
version. New enum values are breaking unless consumers are explicitly required
to accept unknown values.

## Core invariants

1. **Revision endpoints are pinned once per analysis.** Source views and flow
   reuse the same OIDs the manifest pinned. A ref moving mid-analysis is a bug,
   not a race. `read_revision_bytes` takes a `gix::ObjectId`, never a revspec.
   Local worktree reads are bracketed by agreeing before/after fingerprints
   (bounded retries, then a typed `Stale` or build error), so a file changing
   after `Open` or mid-read fails closed instead of being mixed with the old
   manifest. Worktree reads are bounded by the entry budget through
   `Read::take` on the open handle (not a pre-open stat), and worktree text is
   hashed in its canonical form so autocrlf/eol-clean checkouts compare equal
   to their blobs while EOL-only rename differences are still detected.
2. **Old and new never resolve against each other.** Side is part of every
   node identity (`NodeId` carries `side`). Rename detection pairs each deleted
   source with at most one added entry (first in path order), so two added
   entries with identical bytes cannot both claim the same source.
3. **Output ordering is deterministic**: `BTreeMap`/`BTreeSet`, sorted
   `NodeId` order (side, path, kind, byte range, ordinal).
4. **Truth levels are exact**: `PossibleCall` (unique syntax candidate),
   `SemanticCall` (resolver-verified, later phase), `RuntimeExecution`
   (observed, never claimed by static analysis). `Ambiguous` means several
   candidates; `Unresolved` means intentionally unresolved. Neither may fan
   out edges to all candidates; both stay visible.
5. **Invalid UTF-8 is never lossy-converted** before diffing or parsing. Every
   serialized path carries `path`, `pathHex`, and `pathIsLossy`.
6. **Budgets are contract, not tuning knobs**:
   - 4 MB per worktree/diff entry
   - 16 MB total revision bytes per manifest
   - 1 MB per parser file
   - 16 MB parser request (whole-analysis, before reads)
   - 2048 recursion depth (tree walk and every recursive walker, not only the
     main traversal)
   - 16 MiB engine worker stack (`WORKER_STACK_SIZE`): a depth-capped recursion
     still needs a few megabytes in a debug build, which the default
     spawned-thread stack lacks
   - 1,000,000 impact-walk visits (`MAX_IMPACT_VISITS`)
   - 30-second cooperative flow-analysis deadline (private, checked between
     bounded work units, never inside Tree-sitter or one walk step)
   - 120-second private headless wait per phase (`analyze_flow_headless`)
7. **Serialized enums are camelCase**, including notice levels; the golden JSON
   locks this.

## Hard prohibitions (do not touch)

- Never hand-edit `Cargo.lock`. Verify with
  `cargo metadata --locked --format-version 1`.
- Never hand-edit or weaken the architecture guardrails
  (`ALLOWED_DEPENDENCIES`, `NO_IO_MEMBERS`, `NO_PROCESS_MEMBERS`, same-crate
  scans in the architecture suites) or the restriction-lint attributes. Fix
  the root cause instead.
- Never change the dependency direction in `AGENTS.md` without a new ADR +
  guardrail update in the same PR.
- Never delete, rewrite, or silently reuse an ADR number (0004 is reserved).
- Never edit `.github/workflows` action pins to mutable tags; every
  third-party action carries a full 40-character commit SHA with the tag as a
  comment.
- Never commit to `main`, never `--no-verify`, never `--force`, never amend a
  pushed commit.
- Never weaken a test, skip a lint, or hide an error to make CI green.
- Never build a manifest or resolve a call outside the engine.
- Never re-resolve a revision name during an analysis (HEAD, a branch, a
  range endpoint).
- Never let production code iterate a hash collection.
- Never let a partial flow report masquerade as complete: a budget or deadline
  expiry is a terminal failure carrying the reason.
- Never follow symlinks or substitute HEAD/index bytes after a worktree read
  failure; report the outcome instead.
- Never analyze a local side whose worktree fingerprint no longer matches the
  manifest; fail as stale instead.
- Never run external processes or trust repo-local Git config when opening a
  repo. Opening is isolated (`gix::open::Options::isolated()` +
  `strict_config(true)`) and rejects external filter drivers with a typed
  error.
- Never touch `.github/CODEOWNERS`, `dependabot.yml`, or
  `.pre-commit-config.yaml` without a focused, reviewed PR.
- `HANDOFF.md` (and `PLAN.md`) are local, git-ignored state: never commit
  them, never publish them, and never let a stray `git add -A` pick them up.
  Keep a durable backup copy outside the repository and re-verify its SHA-256
  after every edit.
- Do not put plausible-looking fake secrets in fixtures; use obviously inert
  placeholders.

## Where the design lives

| Concern | Source |
| --- | --- |
| Contracts, identity, truth levels | `crates/fd-core/src/lib.rs`, ADR 0003 |
| Repo-open hygiene | `crates/fd-git/src/lib.rs`, ADR 0001 |
| Manifests, changed ranges | `crates/fd-git/src/{manifest,ranges,local,diff}.rs` |
| Pure syntax tier (six families) | `crates/fd-flow/src/lib.rs` |
| Engine (worker, events, deadline, projection, headless) | `crates/fd-analysis/src/{lib,flow,module_graph,projection,headless}.rs` |
| Wire contract, headless driver | ADR 0009 (`docs/adr/0009-flow-report-projection.md`) |
| Cross-file resolution (TS/JS + Python) | ADR 0010 (`docs/adr/0010-cross-file-resolution.md`) |
| Deadline/truncation semantics | ADR 0002 |
| Product shape / surfaces / positioning | ADRs 0005, 0006, 0007 |
| Cache (not implemented) | ADR 0008 |
| Error catalogue | `docs/guardrails.md` |
