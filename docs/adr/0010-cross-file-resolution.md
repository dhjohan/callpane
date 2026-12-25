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

1. TS/JS family -- landed: S11A records the import/export extraction
   described here; S11B adds the resolver and engine integration that consume
   it.
2. Python -- landed (S11C): package/import-from mapping and `__init__`/`__all__`
   semantics.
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

### S11B: TS/JS graph resolution (landed)

The engine builds one `ModuleGraph` per side: present changed results seed
it (never re-read), and named/default import plus re-export/star targets
reachable from them are loaded once into a visited set. Changed results
keep their changed ranges; import-only modules are analyzed with none, so
they never become changed seeds. The graph is not a whole-repository index:
unchanged importers of a changed file are not discovered.

Candidate rules are completed as follows:

- Same-file candidates and imported candidates for a `Direct` call are
  unioned (this tier has no lexical scope). Zero/one/many then map to
  `Unresolved`/`PossibleCall`/`Ambiguous` exactly as before.
- If any matching import cannot be searched completely -- missing module,
  unavailable target, bare/escaping specifier, or an export lookup that
  exceeds its work bound -- uniqueness is poisoned: the site stays
  `Unresolved(NoCandidateInFile)` with the known candidates reported and
  no edge. A partial candidate set is never promoted to `PossibleCall`.
- Export lookup follows explicit exports first. An explicit runtime export
  name (callable or not, recorded by `fd-flow` as
  `explicit_export_names`) shadows every star re-export of that name. One
  conservative exception: a type-only name re-exported through a local
  export list also occupies, because the extractor does not yet distinguish
  it from a value binding there -- that yields a visible non-resolution,
  never a wrong edge;
  `default` is never forwarded through a star. Multiple paths to the same
  `NodeId` deduplicate to one candidate; distinct ids stay `Ambiguous`.
  `import { f } ...; export { f }` is recorded as a re-export edge through
  the import's module. Export recursion tracks active `(module, name)`
  keys per branch, separately from the loading visited set, so cycles
  terminate one branch without hiding sibling branches.
- Specifier probing is first-hit in the order above: an existing but
  unanalyzable winner (oversized, binary, invalid UTF-8, unsupported,
  unreadable, symlink) makes the specifier unavailable rather than
  falling through to a later candidate. Missing/directory candidates fall
  through. Per-file oversized/unreadable targets are unresolved edges with
  one warning notice per target per side; exhausting the shared 16 MB
  budget, the 30-second deadline, or the impact-visit budget remains a
  terminal truncation with no report (ADR 0002). Local target reads are
  bracketed by agreeing before/after fingerprints; persistent disagreement
  is terminal `Stale`.

Impact runs once per side over the graph (`execution_impact_graph`) with
the same fixpoint rules as the single-file rail; the strict single-file
`execution_impact` (F5 pairing validation) is retained as the singleton
wrapper. The combined report is grouped back into the existing per-file
`FileImpact` outcomes, and projections resolve nodes from the whole graph
catalog, so a cross-file evidence node carries its own module's path. No
wire field, truth level, or reason label changes; `schemaVersion` stays 1.

### S11C: Python graph resolution (landed)

`fd-flow` records module-level Python bindings only (direct `module`
children): plain/from/relative/star imports, top-level function/async/
decorated definitions, lambda assignments and identifier aliases resolved
by exact callable range, class and non-callable occupancy as ordered
`Opaque` provider events, conditional compound bindings recorded opaque,
and `__all__` tracking (`all_export_names` for a final literal
list/tuple, `all_export_unresolved` otherwise). An import nested inside a
function or class body is not a top-level statement and never becomes a
module export; a module-level conditional import (including `if
TYPE_CHECKING:`) records its bound name as an ordered `Opaque` occupancy
event -- it poisons uniqueness for that name but is never a callable or
re-export edge, because whether the branch ran is not statically knowable;
`__future__` imports record nothing.

Graph rules for Python, dispatched by the importing file's extension:

- Specifiers are the dotted text as written, leading dots preserved.
  Relative specifiers anchor lexically at the importer's package
  directory (an `__init__.py` importer's directory is the package);
  a root-level importer has no package and resolves nowhere. Absolute
  specifiers anchor at the repository root only -- external modules
  probe missing there and stay quiet (no notice), unlike relative
  misses, which notice. Probing is package-first (`base/__init__.py`,
  then `base.py`), verified against CPython; `.pyi` stubs are never
  probe targets (changed stubs still seed single-file analysis).
  First-hit and unavailable-winner rules mirror TS/JS.
- Only `Direct` calls resolve: from-imports (named/aliased) through
  attribute lookup, and star imports through the target's star rules.
  Plain `import mod` binds a module, so a direct call to that name
  poisons uniqueness; member calls (`mod.g()`, `pkg.sub.g()`) stay
  `ReceiverUntyped` in this slice -- supporting them needs a receiver
  chain on the call site, deferred.
- Export lookup is last-binding-wins over the ordered providers
  (`Local`/`Opaque`/`ReExport`/`StarReExport`), mirroring module
  namespace execution. There is no `default` concept. For
  `from pkg import member`, an attribute bound in `pkg/__init__.py`
  wins; only when unbound does the submodule terminal apply (a bound
  submodule module is complete-empty for direct calls). The loader
  combined-probes the module specifier plus a silent joined-submodule
  fallback, so namespace packages (no `__init__.py`) resolve, and it
  silently loads `__all__`-listed submodules of packages.
- Star eligibility: a literal `__all__` binds exactly its names
  (including underscore names); without one, only public
  namespace-bound names bind (submodule files not imported into the
  package namespace do not). A name listed in `__all__` but unbound is
  an incomplete lookup, as is any star traversal through a module with
  unresolved `__all__`, or past a conditional star import that could
  have bound the name. Explicit from-imports ignore `__all__`
  entirely, as in CPython. An intermediate dotted segment that
  resolves to a plain module file (present without a sibling
  `__init__.py`) is not a package: the whole specifier is unavailable,
  mirroring CPython's `ModuleNotFoundError`.
- Dependencies load only into their own family's graph (a TS/JS exact
  `./b.py` or Python `./b.ts` target stays unavailable), with the same
  budgets, deadline checkpoints, staleness brackets, per-side
  isolation, and grouping/projection as S11B. No wire change.

### Decided behaviors (S11C alignment)

Two review notes were explicitly decided and recorded rather than silently
changed:

- Trailing-star poisoning (review finding F10). A star import appearing after
  the last explicit binding of a name poisons completeness unconditionally,
  even when that star provably cannot bind the name (for example, when the
  target's literal `__all__` excludes it). This conservative rule is retained:
  it never claims a wrong candidate, only declines to claim a possibly wrong
  one. The refinement -- poison only when the star can bind the name -- would
  require resolving every trailing star and applying last-binding-wins
  replacement to the stars that do bind the name. That is a resolution-tier
  behavior change with new edge cases and belongs in a focused PR with a
  red-proof regression, not in a docs-alignment step. Deferred.
- Empty-decisive withdrawal for the star arm (#58 review note (a)). The
  explicit-import arm withdraws its claim when the lookup is complete, binds
  nothing decisively, and the call site is nested; the star arm (no explicit
  binding) does not, and a unique same-file candidate stays claimable as
  `PossibleCall`. This asymmetry is deliberate and pinned by
  `python_star_import_empty_all_binds_nothing_and_dynamic_all_poisons`: a
  `PossibleCall` to a unique syntactic candidate is within the syntax tier's
  contract (ADR 0003), and the withdrawal is a refinement, not a correctness
  requirement. Changing it would flip the pinned test and needs its own
  explicit decision and review. Retained as-is.
