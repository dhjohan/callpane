# ADR 0010: Cross-file execution-flow resolution

- Status: Accepted
- Date: 2026-12-14

## Context

The syntax and resolution tiers currently analyze one file-revision at a time.
Every cross-file call resolves to `NoCandidateInFile` even when the callee is
imported from a sibling module, understating the execution flow of a diff.

The graph must not guess: a wrong cross-file edge is worse than a visible
non-resolution. It also must not widen the wire contract or claim a new truth
level. Existing labels and ADR 0003 remain binding.

## Decision

### Scope and delivery order

Resolution grows in language-family slices, each in its own PR:

1. TS/JS family (this slice): import/export extraction only. The resolver and
   engine integration (S11B) consume the metadata described here.
2. Python: package/import-from mapping and `__init__`/`__all__` semantics.
3. Rust: `use` paths, `mod` declarations, `pub` visibility and re-exports.
4. Go: `go.mod` module resolution, capitalized exports, directory packages.

This ADR records the shared contract and the TypeScript/JavaScript rules. Later
slices extend it in the same file; they do not need a new ADR unless the
contract changes.

### The per-side module graph

- The graph is built independently per revision side. A node from the old side
  never resolves against a node from the new side (invariant 2).
- Per changed file, only files reachable through its import specifiers are
  analyzed; a visited set prevents duplicate work and cycles. The graph is not
  a whole-repository index.
- Import-target reads follow the same byte budget, parser budget, freshness,
  and absence rules as changed-file reads. Over-budget or unreadable targets
  are unresolved edges (`NoCandidateInFile`) with a visible notice, never a
  fabricated candidate.
- The graph is built for both sides and passed to the existing resolution
  tier. `FileResolution`, `ImpactReport`, and the flow wire format are
  unchanged.

### TypeScript/JavaScript import and export rules

Supported sources are `.ts`, `.tsx`, `.js`, `.jsx`, `.mts`, `.cts`, `.mjs`,
and `.cjs`. Extraction records ES module import/export syntax; CommonJS
`require` and `module.exports`, as well as TypeScript `import = require(...)`
and `export =`, produce no callable edge in this slice. Resolution is
relative-only in this slice:

- `./mod` and `../mod` resolve relative to the importing file's canonical
  directory.
- Resolution tries the exact bytes, the supported extensions above, then a
  directory `index` with each supported extension.
- Resolution never leaves the repository root.
- Bare specifiers (`react`, `@scope/pkg`) are unresolved and stay
  `NoCandidateInFile`.
- A specifier that escapes the repository, does not exist, or points at an
  unsupported extension is likewise unresolved.

Extraction records, per file-revision:

- imports: named, default, namespace, and side-effect imports, including
  aliases (`{g as f}` records exported `g`, local `f`), with the exact
  specifier text for the resolver.
- exports: local named exports (direct declarations, export lists, re-export
  lists from another module, star re-exports), default exports, and exported
  function-valued `const`/`let`/`var` bindings when the initializer is
  directly a callable expression, optionally wrapped in parentheses, `as`, or
  `satisfies`. Conditional callable expressions are not exported edges. A
  callable's identity stays its `NodeId`.

`export * as ns from "..."` creates a namespace binding rather than an
individual callable candidate and is deliberately not recorded as a
callable export edge.

Type-only imports and exports (`import type`, inline `type` specifiers, and
`export type`) bind types rather than callables and produce no import or
export edge.

Specifier text is decoded only when it is a single static string literal with
no escape sequences; a dynamic or escaped specifier yields no import edge and
stays unresolved. This is a deliberate limitation, not silent data loss.

### Candidate rules

For a `Direct` call whose callee name is an imported name:

1. Resolve the importing module specifier through the per-side graph.
2. Resolve the exported name in the target module, following at most a bounded
   export-reexport chain (each hop goes through the same visited set).
3. Exactly one callable candidate: `PossibleCall`.
   Several callable candidates: `Ambiguous` with all candidates reported and no
   fan-out, exactly as same-file ambiguity is handled.
   No candidate: `Unresolved` with `NoCandidateInFile`.
4. Namespace imports (`ns.g()`) stay `ReceiverUntyped`; member calls on an
   untyped receiver stay `ReceiverUntyped`; computed shapes stay
   `BoundaryShape`; constructor calls stay `ConstructorDeferred`; anonymous
   callees stay `AnonymousCallee`.

Named imports bind to the export of the same name. Aliases bind to the source
name. Default imports bind to the module's `default` export. Re-export lists
and star re-exports participate in candidate lookup. A default export backed
by an anonymous function/arrow is a candidate for the `default` name.

A module with no callable candidate for the requested name exports nothing
for it; there is no accidental match on test-module names, comments, or
non-callable values.

### Diagnostics and notices

Unresolvable or unsupported imports do not invent nodes or names and do not
partially mutate a report: they produce `Unresolved(NoCandidateInFile)` as an
ordinary boundary, and an unreadable/over-budget import target produces a
structured notice plus the same outcome. The raw evidence and projections
remain the wire contract; new fields are not added in v1.
