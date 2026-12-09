# ADR 0005: Product shape — three synchronized reading surfaces

- Status: Accepted
- Date: 2026-12-09

## Context

The original MVP was a file-manifest reader (changed-file list + source pane),
with an execution-flow graph as a later slice. A competing product concept
("FlowDiff") demonstrated that reviewers do not think in files: they follow
execution paths. Two traps define this space: indexing delay (never make the
user wait for a whole-repository scan) and editor abandonment (never pitch a
replacement for VS Code/Cursor).

The problem question our product answers is: **"What changed, and how do these
changes connect — and how deep can I read those connections right now?"** A
flat file list answers the first half only.

## Decision

The desktop product is three synchronized surfaces:

1. **Left rail — blast radius.** Modified entry points (HTTP routes, CLI
   handlers, exported functions, tests) and orphan/unreferenced helpers,
   ranked by execution impact (callers, fan-out), not by file path. Changed
   files remain visible as a secondary grouping; the manifest reader is not
   removed, it becomes the fallback view.
2. **Center workspace — horizontal execution columns.** The changed entry-point
   function sliced to its body with inline word-level diffs. Clicking a call
   slides the next column open to the right with a connector trace to the
   call site; columns are capped by window width with keyboard navigation
   (h/l between columns, j/k between hunks/call sites, Esc pops a column).
3. **Bottom sticky context dock.** Struct / interface / class / enum / type
   definitions referenced by the focused function, highlighting altered fields,
   plus an inline review-comment box.

Constraints carried from the engine plan: old/new sides are explicit (never
mixed in one column panes), boundary nodes (ambiguous/unresolved calls) are
inspectable, and layout is deterministic in logical coordinates (pan/zoom and
viewport never feed back into layout).

## Consequences

- The UI slice consumes precomputed layout + word-level ranges from fd-flow /
  fd-analysis; no parsing or layout in the UI crate.
- Deterministic badges ([ORPHAN]/[SENSITIVE]/[FAN-OUT xN], ADR 0009 sibling in
  the plan's S9) live on the rail, computed from the graph statistics.
- The source-reader slice stays in the plan: it is the flow-analysis-failure
  fallback and the drill-down target.
- v0.1 excludes in-app editing; review happens via comments and export (ADR
  0006).