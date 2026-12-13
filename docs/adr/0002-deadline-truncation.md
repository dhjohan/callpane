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

The flow worker imposes a wall-clock deadline on an `AnalyzeFlow` request in
addition to the byte budgets. It checks the deadline at safe boundaries
between manifest entries and between completed file sides. On expiry the
outcome is a terminal `FlowFailed` carrying the truncation reason, never a
partial graph presented as ready.

- Whole-analysis expiry is *data*: a terminal `FlowFailureReason::Truncated`
  names the deadline. Per-file suppression may use
  `RevisionSuppression::BudgetExceeded`, but a partial flow graph is never
  published as a ready report.
- Cancellation is cooperative at safe boundaries; Tree-sitter and one impact
  walk step are not interrupted. A single parser file is bounded by the 1 MB
  parser budget and one impact walk by `MAX_IMPACT_VISITS`, so a bounded work
  unit may overrun the deadline but cannot run unbounded.
- A deadline that expires still yields a usable manifest and source reader:
  flow failure never removes the file list.
- Queues are bounded and latest-request coalescing applies; shutdown closes
  queues and wakes waiters even when a deadline has just expired.
- Current engine default: a private 30-second flow-analysis deadline, measured
  from the start of `AnalyzeFlow` processing and excluding `Open`/manifest
  construction.

## Consequences

- No silent degradation: the user always sees *why* a result is partial.
- No unbounded worker: checks bound accumulation between bounded work units;
  one parser file or impact step may overrun by its own budget.
- The manifest/source-reader slice stays useful even when analysis times out,
  which is the product requirement that makes a deadline acceptable at all.
- Deadline values are engine options, not user-facing tuning knobs; changing
  them requires a PR that justifies the new bound.