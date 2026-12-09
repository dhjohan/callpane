# ADR 0007: Language scope — TypeScript/JS family, Python, Rust, Go

- Status: Accepted
- Date: 2026-12-09

## Context

The original `fd-core::Language` table covered only the TypeScript/JSX family
(`.ts .mts .cts .tsx .js .mjs .cjs .jsx`). The competing product concept starts
with four languages: TypeScript/JS, Python, Rust, Go — which matches both the
stress-test repositories the plan already requires (Django-style FastAPI
service, Rust workspace with macros, Go microservice, TS monorepo) and the
ecosystem of AI-generated PRs reviewers actually receive.

## Decision

The structural (Tier-1) tier supports exactly five language families:

| Family | Extensions | Grammar |
|---|---|---|
| TypeScript | `.ts .mts .cts` | tree-sitter-typescript (ts grammar) |
| TSX | `.tsx` | tree-sitter-typescript (tsx grammar) |
| JavaScript | `.js .mjs .cjs`, `.jsx` | tree-sitter-javascript (+ jsx) |
| Python | `.py .pyi` | tree-sitter-python |
| Rust | `.rs` | tree-sitter-rust |
| Go | `.go` | tree-sitter-go |

Everything else stays `Language::Unknown` and `supports_flow_analysis() == false`;
unknown extensions are suppressed/visible, never analyzed. Syntax highlighting
uses tree-sitter-highlight for the same families.

Extraction rules from the original plan (functions, methods, closures,
constructors, this-calls, direct calls, noncomputed member calls, computed and
dynamic calls as boundaries, module containers) are implemented per grammar;
where a grammar lacks a construct (e.g. no `this` in Go), the construct simply
does not appear — no per-language rules leak into core contracts.

## Consequences

- `fd-core::Language` gains variants in a backward-compatible way (new variants,
  golden JSON updated in the same PR).
- The dependency spike per grammar crate must verify: registry presence, not
  yanked, license (MIT for tree-sitter grammars — compatible), `rust_version`
  <= MSRV 1.100.0, and the grammar API for the pinned version. All grammar
  crates sit behind workspace features so the default build stays lean.
- tree-sitter-highlight (0.27.2, MSRV 1.90) is added as a dependency of the UI
  highlight path, not of fd-flow's analysis path — analysis never depends on
  rendering.
- Semantic tier (ADR in S12) targets vtsls/rust-analyzer/basedpyright/gopls —
  the LSPs users already run for these languages.