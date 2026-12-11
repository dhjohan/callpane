# ADR 0003: Truth levels for call claims

- Status: Accepted
- Date: 2026-12-10

## Context

CallPane answers "what changed, and how might those changes affect the possible
execution flow?" Static analysis of source code can only ever support some of
those claims. A tool that quietly upgrades a syntax-level guess into "this is
the verified runtime execution path" teaches its users to trust it wrongly —
and wrong trust is worse than no answer.

## Decision

Every call the engine reports is tagged with exactly one truth level:

| Level | Meaning | Required wording |
|---|---|---|
| `PossibleCall` | A conservative syntax rule found exactly one candidate | "possible call" |
| `SemanticCall` | A language service or equivalent resolver verified the target | only after the semantic tier |
| `RuntimeExecution` | Profiling or tracing observed the call execute | never claimed by static analysis |

And every unresolved call is classified instead of being dropped:

- `Ambiguous` — multiple candidates remain possible. It must NOT fan out into
  edges to every candidate; it becomes one boundary node per callsite.
- `Unresolved` — the current analysis intentionally could not resolve the call.
  Also a boundary node per callsite, never collapsed into a shared catch-all.

Supporting rules:

- Unsupported, binary, oversized, and unavailable files stay visible in the
  manifest and in statistics; analysis limitations are represented in data
  (notices, suppressions, statistics), never hidden in logs.
- Old and new revisions never resolve against each other; side is part of every
  node identity.
- A `PossibleCall` is still a real edge (it is the product's useful output);
  it simply must never be presented as verified.
- A later semantic tier upgrades edges to `SemanticCall` with resolver
  provenance tagged on the edge, and downgrades back to `PossibleCall` if the
  server fails — never silently upgrading.

## Consequences

- DTO names, CLI output, and future UI labels all use the same terminology:
  PossibleCall / SemanticCall / RuntimeExecution; Ambiguous / Unresolved.
- The UI may show approximate badges (`~`) only as a rendering of
  `PossibleCall`, never as a synonym for verified execution.
- Boundary nodes stay inspectable, so "we couldn't resolve this" is a feature,
  not a failure.
- Future phases that add LSP resolution must preserve the distinction: a
  verified upgrade is tagged, not assumed.