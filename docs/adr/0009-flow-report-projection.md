# ADR 0009: Flow report projection and the headless wire contract

- Status: Accepted
- Date: 2026-12-13

## Context

`callpane flow` will expose the engine's flow report to non-Rust consumers.
Two facts shape the design. First, `fd-flow` types (`NodeId`, `Callable`,
`CallSite`, ...) are engine-internal evidence, and the dependency rules forbid
the CLI from depending on `fd-flow` directly: there is exactly one analysis
path, and it is the engine. Second, raw evidence and headless evidence answer
different questions: the engine needs total, precise `NodeId`s for its own
reasoning; a renderer or a script needs small, stable, code-free references it
can index, compare, and serialize without re-deriving anything.

Any drift between the two would present an identical-looking but wrong graph
to the consumer. The projection must therefore be derived from the same result
object that carries the raw evidence, in one pass, and the raw evidence stays
authoritative.

This ADR records the public contract before its implementation lands in stages
(S10b2A projection + this ADR, S10b2B the projection test matrix, S10b3 the
headless driver, S10b4 the `callpane flow` command). No implementation PR may
widen the contract recorded here without a new ADR.

## Decision

### Engine projection (S10b2)

- `SideOutcome::Analyzed` gains `present: bool` and `projection: SideProjection`.
  An absent side (added or deleted file) is analyzed with `present: false`.
  Absence is never a suppression reason: a side is `Skipped` only for a stated
  reason (binary, oversized, unsupported language, an internal analysis
  failure, or a diff or line-anchoring budget exceeded) - a reason that can
  also apply to a side that happens to be absent, so an added binary file's
  missing old side is `Skipped`, not analyzed.
- `SideProjection { parse_status, nodes, changed, impacted, boundaries }`:
  - `nodes` is flat, role-agnostic, and sorted by the existing `NodeId` order
    (side, path, kind, byte range, ordinal). Kind rank is module < callable <
    call.
  - Only nodes referenced by `changed`, `impacted[].callable`,
    `impacted[].via`, or `boundaries[].site` are projected. Unreferenced nodes
    do not appear.
  - `changed`, `impacted[].callable`, `impacted[].via`, and
    `boundaries[].site` are `usize` indices into `nodes`. Indices are local
    to one file side; they are not persistent identities and never compare
    across sides.
  - `ProjectedNode` carries its own `path` bytes, `side`, `kind`
    (`module`/`callable`/`call`), `callable_kind` / `call_kind` labels,
    `start_byte`, `end_byte`, `ordinal`, `partial`, optional callable `name`,
    and optional call-site `callee`. Anonymous callables keep `null` names.
- `ProjectedImpacted { callable, via }` and `ProjectedBoundary { site, level,
  reason }` mirror the raw shapes with indices in place of `NodeId`s.
- `FileImpact` carries `old_path: Option<Vec<u8>>` so renames preserve the old
  path. Old-side projected nodes use the rename-source path because their byte
  ranges apply to those bytes. Rename detection is the exact-blob rule in both
  manifests, so a renamed entry's two sides are byte-identical: a pure rename
  of analyzable content discloses no execution-flow change, and both of its
  projections are empty (a stated suppression can instead leave both sides
  `Skipped`, with no projection to be empty). Consumers that need path
  propagation read the node's own path: the projection carries it, and the
  partial-parse warning names the parsed side's path.
- The projection is built from the same result object and the same impact
  report the raw fields carry, in one pass. A referenced id missing from that
  same result is a terminal `FlowFailureReason::Read` (defensive; unreachable
  by construction), never a silently dropped node. Since S11B (ADR 0010), the
  "same result" is the changed file's whole same-side module graph: a
  cross-file evidence node is cataloged from its own module's result and
  carries its own path, while indices and ordering rules are unchanged.
- Hash collections are not used; iteration is `BTreeMap`/`BTreeSet` order.
- Node ordering uses the `NodeId` `Ord` implementation; nothing else may
  reorder `nodes`.
- An analyzed side with a partial parse emits exactly one warning:
  `{path} ({side}): parsed partially; nodes in error subtrees or beyond the
  extraction depth limit are omitted`. In THIS notice `{path}` is the path of
  the side that was actually parsed (the rename source for an old side) and
  `{side}` is `old` or `new`. Per-side dependency notices (oversized,
  unreadable, binary, invalid UTF-8, wrong-family, unsupported, internal, and
  a dependency's own partial parse) carry the same `({side})` marker, so one
  target's problem on each side is a distinct notice (ADR 0010: one warning
  per target per side). The remaining engine flow notices (missing-import,
  changed-range suppression, submodule skip) name the manifest entry path. A
  skipped side receives no partial notice.
- Engine flow notices render paths through one lossless helper: valid UTF-8 is
  unchanged; invalid UTF-8 is explicitly marked and carries its exact
  lowercase-hex bytes. Nothing is silently lossy.
- Raw `changed`/`impacted`/`boundaries` remain authoritative. Consumers that
  need byte-exact identity read the raw fields; consumers that render read the
  projection. Both describe one analysis.

### Headless driver (S10b3, recorded here)

```rust
pub fn analyze_flow_headless(
    repo: &RepoContext,
    target: &DiffTarget,
) -> Result<HeadlessFlow, HeadlessFlowError>;

pub struct HeadlessFlow {
    pub snapshot: Arc<EngineSessionSnapshot>,
    pub report: Arc<FileImpactReport>,
}

pub enum HeadlessFlowError {
    Open { reason: String },
    Flow(FlowFailureReason),
    Engine { reason: String },
}
```

- Sends `Open { target, generation: 0 }`, waits for `SessionOpened`, then sends
  `AnalyzeFlow { generation: 0 }`. The snapshot returned is the one carried by
  `SessionOpened`; `open_snapshot` is not called separately.
- `ProgressChanged` is ignored for protocol validation. Exactly one
  `SessionOpened`, then exactly one terminal event, is permitted.
- `OpenFailed` maps to `Open`; `FlowFailed` after a valid session maps to
  `Flow`; everything unexpected, stale, duplicated, missing, or unsupported
  maps to `Engine`. A failed enqueue maps to `Engine`; a timeout maps to
  `Engine`.
- One private 120-second wait constant covers the headless path, applied per
  phase (the open wait and the analysis wait each get the full 120 seconds;
  real work is bounded well below it by the engine's internal 30-second flow
  deadline); it is an engine option, not a CLI or environment knob. A private
  helper accepting `Duration` makes the zero-duration timeout test
  deterministic.
- The worker is shut down and joined on every return path. A failure returns
  no snapshot and no partial report.
- `Display` and `Error` are implemented for `FlowFailureReason` and
  `HeadlessFlowError`; `Flow` preserves its source. The CLI prints the
  top-level message and exits 1.

### Wire contract (S10b4, recorded here)

`schemaVersion` is numeric `1`. `generation` is not serialized. `target` is
fd-core's structured `DiffTarget`.

Top-level fields: `schemaVersion`, `target`, `from`/`to` or `base` as pinned
hex OIDs, `files`, `notices`, `counts`.

Every serialized path carries `path`, `pathHex`, and `pathIsLossy`. Renames add
`oldPath`, `oldPathHex`, and `oldPathIsLossy`. Hex is lowercase and has no
`0x` prefix. `pathHex` is always present.

An analyzed side serializes as:

```text
outcome, present, parseStatus, changed, impacted, boundaries, nodes
```

A skipped side serializes only `outcome` and `suppression`.

A node always carries `path`, `pathHex`, `pathIsLossy`, `side`, `kind`,
`callableKind`, `callKind`, `startByte`, `endByte`, `ordinal`, `partial`,
`name`, and `callee`. `name`, `callee`, `callableKind`, and `callKind` are
explicitly `null` when inapplicable.

Notices are manifest first, then flow, each with `source`, `level`, `message`.
Counts are computed by the CLI: `fileCount`, `analyzedSides`, `presentSides`,
`skippedSides`, `partialSides`, `changedCount`, `impactedCount`,
`boundaryCount`, `noticeCount`. `partialSides` counts analyzed
`partialParse` sides only.

Text renders the same DTO. Files are in manifest order; sides are old then
new; nodes are printed once as `#0`, `#1`, ... with changed/impacted/boundary
evidence and complete `via` chains referencing those indices. Text labels are
`<module>`, `<anonymous>`, and `<unknown>`; JSON keeps `null`.

Compatibility: additive optional JSON object fields may stay within version 1.
Removing, renaming, or changing field or evidence-reference semantics requires
a new version. New enum values are breaking unless consumers are explicitly
required to accept unknown values.

Scope: `schemaVersion` versions THIS flow wire document only. The
`callpane manifest` output is a CLI rendering of the manifest data -- text and
JSON are two renderings of one `ManifestReport` DTO -- not a versioned engine
wire contract, and it carries no `schemaVersion`; its shape changes to date
have been additive. Stamping a version marker now would prematurely freeze a
shape that is not yet a published contract. Decision (S11C alignment): do not
add `schemaVersion` to `ManifestReport`; if the manifest JSON ever becomes a
stable machine-consumed contract, promote it to a versioned document in a new
ADR rather than retroactively stamping a field.

`callpane flow` uses the existing target grammar and `--format text|json`;
default is text. There is no budget/time/timeout knob. The flow path uses
checked `write_all` and explicit `flush`. Exit codes: `0` for success
including skipped/partial sides, `1` for open/flow/engine/serialization/write
failures (no stdout on the primary error path), `2` for usage errors. Text and
JSON share one DTO and must agree on every count.

## Consequences

- The CLI never names `fd-flow` types; fd-analysis exposes plain projection
  data and the engine owns the mapping.
- Indices are positional and valid only within one file side; persisting them
  across analyses or comparing them across sides is invalid by construction.
- The raw evidence remains the escape hatch for anything the projection does
  not carry (bytes, ranges of unreferenced nodes); the wire never invents
  values.
- Truth levels are unchanged (ADR 0003): static analysis reports PossibleCall,
  Ambiguous, Unresolved only; `SemanticCall` and `RuntimeExecution` remain
  unclaimable. Ambiguous/unresolved never fan out edges; they appear as
  boundaries.
- The determinism of the report (BTree order everywhere, pinned OIDs, one
  analysis per command) now extends to the serialized form; a byte-identical
  rerun of the same target must produce a byte-identical document.
