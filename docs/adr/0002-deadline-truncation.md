# ADR 0002: Wall-clock deadline and truncation semantics

- Status: Accepted
- Date: 2026-12-10

## Context

The plan budgets bytes and recursion (4 MB per file, 16 MB per request, 2048
recursion depth) but bytes alone do not bound *time*: a pathological repository
or a pathological parse can consume unbounded wall-clock inside Tree-sitter,
inside a gix operation, or inside layout. Meanwhile a budget or deadline
expiry is a correctness hazard in the other direction too: a partial result
that looks complete would silently lie about what was analyzed.

## Decision

Analysis requests carry a wall-clock deadline in addition to the byte budgets.
The flow worker checks the deadline at safe boundaries (between files, between
extraction recursion frames, before layout). On expiry the outcome is a
terminal `FlowFailed` carrying the truncation reason, never a partial graph
presented as ready.

- Expiry is *data*: `RevisionSuppression::BudgetExceeded` and a structured
  `Notice` explaining what was truncated, never a silent empty result.
- Cancellation is cooperative at safe boundaries; Tree-sitter itself is not
  interrupted mid-parse. A single oversized file is bounded by the 1 MB parser
  file budget, so no single parse can run unbounded.
- A deadline that expires still yields a usable manifest and source reader:
  flow failure never removes the file list.
- Queues are bounded and latest-request coalescing applies; shutdown closes
  queues and wakes waiters even when a deadline has just expired.

## Consequences

- No silent degradation: the user always sees *why* a result is partial.
- No hung workers: the deadline bounds total analysis time per generation.
- The manifest/source-reader slice stays useful even when analysis times out,
  which is the product requirement that makes a deadline acceptable at all.
- Deadline values are engine options, not user-facing tuning knobs; changing
  them requires a PR that justifies the new bound.