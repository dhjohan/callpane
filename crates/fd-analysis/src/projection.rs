//! Engine-owned projection of a flow report for headless consumers.
//!
//! The raw report remains authoritative. This projection carries only the
//! metadata and evidence indices needed by a consumer that should not depend
//! on fd-flow types. Indices are local to one file side; they are not
//! persistent identities.

use std::collections::{BTreeMap, BTreeSet};

use fd_core::RevisionSide;
use fd_flow::{
    CallKind, CallSite, Callable, CallableKind, NodeId, ParseStatus, RevisionAnalysisResult,
    RevisionSide as FlowSide,
};

use crate::flow::{ImpactBoundary, Impacted, TruthLevel, UnresolvedReason};
use crate::module_graph::ModuleGraph;

/// Deterministic projected evidence for one side of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideProjection {
    /// Stable parse status label for this side.
    pub parse_status: &'static str,
    /// Nodes referenced by the changed set, impact chains, or boundaries.
    pub nodes: Vec<ProjectedNode>,
    /// Indices of changed module/callable nodes, in raw evidence order.
    pub changed: Vec<usize>,
    /// Impacted callables with their evidence chains as node indices.
    pub impacted: Vec<ProjectedImpacted>,
    /// Boundaries the analysis refused to cross, with reason labels.
    pub boundaries: Vec<ProjectedBoundary>,
}

/// One caller changed by an impact edge, rendered as node indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedImpacted {
    /// Index of the impacted callable in `nodes`.
    pub callable: usize,
    /// Indices forming the evidence chain, in raw evidence order.
    pub via: Vec<usize>,
}

/// One boundary the impact rail would not cross.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedBoundary {
    /// Index of the call site in `nodes`.
    pub site: usize,
    /// Stable truth-level label.
    pub level: &'static str,
    /// Stable reason label for unresolved boundaries.
    pub reason: Option<&'static str>,
}

/// One referenced node with every identity and syntax field the wire exposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedNode {
    /// Canonical Git path bytes belonging to this node's side.
    pub path: Vec<u8>,
    /// Side this node belongs to.
    pub side: RevisionSide,
    /// `module`, `callable`, or `call`.
    pub kind: &'static str,
    /// Callable subtype when `kind` is `callable`.
    pub callable_kind: Option<&'static str>,
    /// Call subtype when `kind` is `call`.
    pub call_kind: Option<&'static str>,
    /// Zero-based inclusive byte offset.
    pub start_byte: usize,
    /// Zero-based exclusive byte offset.
    pub end_byte: usize,
    /// Ordinal assigned by fd-flow for this node kind and byte range.
    pub ordinal: u32,
    /// Whether this node was parsed from partial input.
    pub partial: bool,
    /// Callable name when the syntax node has one; never invented.
    pub name: Option<String>,
    /// Call-site callee text when fd-flow extracted one.
    pub callee: Option<String>,
}

/// Parse status label used by the headless wire.
fn parse_status_label(status: ParseStatus) -> &'static str {
    match status {
        ParseStatus::Clean => "clean",
        ParseStatus::PartialParse => "partialParse",
    }
}

/// Truth-level label used by the headless wire.
fn truth_level_label(level: TruthLevel) -> &'static str {
    match level {
        TruthLevel::PossibleCall => "possibleCall",
        TruthLevel::Ambiguous => "ambiguous",
        TruthLevel::Unresolved => "unresolved",
    }
}

/// Unresolved-reason label used by the headless wire.
fn unresolved_reason_label(reason: UnresolvedReason) -> &'static str {
    match reason {
        UnresolvedReason::NoCandidateInFile => "noCandidateInFile",
        UnresolvedReason::AnonymousCallee => "anonymousCallee",
        UnresolvedReason::BoundaryShape => "boundaryShape",
        UnresolvedReason::ReceiverUntyped => "receiverUntyped",
        UnresolvedReason::ConstructorDeferred => "constructorDeferred",
    }
}

/// Render a path for a human or log-facing flow message.
///
/// Valid UTF-8 is rendered unchanged. Invalid UTF-8 is explicitly marked and
/// carries its exact lowercase-hex bytes so the message is lossless rather
/// than silently substituting replacement characters.
pub(crate) fn display_path(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => format!(
            "{} (non-UTF-8; hex: {})",
            String::from_utf8_lossy(bytes),
            hex_encode(bytes)
        ),
    }
}

/// Render a slice of bytes as lowercase hex without separators.
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn callable_kind_label(kind: CallableKind) -> &'static str {
    match kind {
        CallableKind::Function => "function",
        CallableKind::Generator => "generator",
        CallableKind::Method => "method",
        CallableKind::Constructor => "constructor",
        CallableKind::Closure => "closure",
    }
}

fn call_kind_label(kind: CallKind) -> &'static str {
    match kind {
        CallKind::Direct => "direct",
        CallKind::ThisMethod => "thisMethod",
        CallKind::NoncomputedMember => "noncomputedMember",
        CallKind::ConstructorCall => "constructorCall",
        CallKind::Computed => "computed",
        CallKind::Unsupported => "unsupported",
    }
}

fn side(side: FlowSide) -> RevisionSide {
    match side {
        FlowSide::Old => RevisionSide::Old,
        FlowSide::New => RevisionSide::New,
    }
}

fn referenced_ids(
    changed: &[NodeId],
    impacted: &[Impacted],
    boundaries: &[ImpactBoundary],
) -> BTreeSet<NodeId> {
    let mut ids = BTreeSet::new();
    ids.extend(changed.iter().cloned());
    for impacted in impacted {
        ids.insert(impacted.callable.clone());
        ids.extend(impacted.via.iter().cloned());
    }
    for boundary in boundaries {
        ids.insert(boundary.site.clone());
    }
    ids
}

fn project_callable(callable: &Callable, callable_role: Option<CallableKind>) -> ProjectedNode {
    let kind = if callable_role.is_some() {
        "callable"
    } else {
        "module"
    };
    ProjectedNode {
        path: callable.id.path.clone(),
        side: side(callable.id.side),
        kind,
        callable_kind: callable_role.map(callable_kind_label),
        call_kind: None,
        start_byte: callable.id.byte_range.start,
        end_byte: callable.id.byte_range.end,
        ordinal: callable.id.ordinal,
        partial: callable.partial,
        name: callable.name.clone(),
        callee: None,
    }
}

fn project_callsite(callsite: &CallSite) -> ProjectedNode {
    ProjectedNode {
        path: callsite.id.path.clone(),
        side: side(callsite.id.side),
        kind: "call",
        callable_kind: None,
        call_kind: Some(call_kind_label(callsite.kind)),
        start_byte: callsite.id.byte_range.start,
        end_byte: callsite.id.byte_range.end,
        ordinal: callsite.id.ordinal,
        partial: callsite.partial,
        name: None,
        callee: callsite.callee.clone(),
    }
}

fn failure(path: &[u8], detail: &'static str) -> crate::FlowFailureReason {
    crate::FlowFailureReason::Read {
        path: path.to_vec(),
        reason: format!("flow projection {detail}"),
    }
}

fn node_index(
    index: &BTreeMap<NodeId, usize>,
    id: &NodeId,
    failure_path: &[u8],
) -> Result<usize, crate::FlowFailureReason> {
    index.get(id).copied().ok_or_else(|| {
        failure(
            failure_path,
            "referenced a node missing from its own projection",
        )
    })
}

/// Build the deterministic, referenced-only projection for one analyzed side.
///
/// Every referenced id must come from `result` (the same object the
/// impact report was built from), so the `Read` failure below is
/// unreachable by construction: it is the defensive edge for a future
/// refactor that breaks that invariant, not an expected outcome.
pub(crate) fn project_side(
    result: &RevisionAnalysisResult,
    failure_path: &[u8],
    changed: &[NodeId],
    impacted: &[Impacted],
    boundaries: &[ImpactBoundary],
) -> Result<SideProjection, crate::FlowFailureReason> {
    project_with_results(
        &[result],
        result,
        failure_path,
        changed,
        impacted,
        boundaries,
    )
}

/// Build the projection for one changed file's side from its whole
/// same-side graph (ADR 0010): referenced ids may name callables and call
/// sites in loaded dependency modules, and each projected node carries its
/// own module's path. `result` supplies the side's own parse status. A
/// referenced id missing from the graph is the same defensive terminal
/// failure as in [`project_side`].
pub(crate) fn project_side_with_graph(
    graph: &ModuleGraph,
    result: &RevisionAnalysisResult,
    failure_path: &[u8],
    changed: &[NodeId],
    impacted: &[Impacted],
    boundaries: &[ImpactBoundary],
) -> Result<SideProjection, crate::FlowFailureReason> {
    let results: Vec<&RevisionAnalysisResult> = graph.modules().values().collect();
    project_with_results(
        &results,
        result,
        failure_path,
        changed,
        impacted,
        boundaries,
    )
}

fn project_with_results(
    results: &[&RevisionAnalysisResult],
    root: &RevisionAnalysisResult,
    failure_path: &[u8],
    changed: &[NodeId],
    impacted: &[Impacted],
    boundaries: &[ImpactBoundary],
) -> Result<SideProjection, crate::FlowFailureReason> {
    let referenced = referenced_ids(changed, impacted, boundaries);
    let mut candidates: Vec<(NodeId, ProjectedNode)> = Vec::with_capacity(referenced.len());

    for result in results {
        if referenced.contains(&result.module.id) {
            candidates.push((
                result.module.id.clone(),
                project_callable(&result.module, None),
            ));
        }
        for callable in &result.callables {
            if referenced.contains(&callable.id) {
                candidates.push((
                    callable.id.clone(),
                    project_callable(callable, Some(callable.kind)),
                ));
            }
        }
        for callsite in &result.callsites {
            if referenced.contains(&callsite.id) {
                candidates.push((callsite.id.clone(), project_callsite(callsite)));
            }
        }
    }

    candidates.sort_by(|(left, _), (right, _)| left.cmp(right));
    candidates.dedup_by(|a, b| a.0 == b.0);
    if candidates.len() != referenced.len() {
        return Err(failure(
            failure_path,
            "found a different number of nodes than the referenced set holds",
        ));
    }

    // One pass builds both the node table and the id -> position map, so no
    // node is cloned twice.
    let mut nodes = Vec::with_capacity(candidates.len());
    let mut index = BTreeMap::new();
    for (position, (id, node)) in candidates.into_iter().enumerate() {
        index.insert(id, position);
        nodes.push(node);
    }

    let changed = changed
        .iter()
        .map(|id| node_index(&index, id, failure_path))
        .collect::<Result<Vec<_>, _>>()?;
    let impacted = impacted
        .iter()
        .map(|item| {
            let via = item
                .via
                .iter()
                .map(|id| node_index(&index, id, failure_path))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ProjectedImpacted {
                callable: node_index(&index, &item.callable, failure_path)?,
                via,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let boundaries = boundaries
        .iter()
        .map(|boundary| {
            Ok(ProjectedBoundary {
                site: node_index(&index, &boundary.site, failure_path)?,
                level: truth_level_label(boundary.level),
                reason: boundary.reason.map(unresolved_reason_label),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(SideProjection {
        parse_status: parse_status_label(root.parse_status),
        nodes,
        changed,
        impacted,
        boundaries,
    })
}

#[cfg(test)]
mod display_tests {
    use super::display_path;

    #[test]
    fn a_valid_utf8_path_is_rendered_unchanged() {
        assert_eq!(
            display_path(b"crates/fd-analysis/src/lib.rs"),
            "crates/fd-analysis/src/lib.rs"
        );
    }

    #[test]
    fn an_invalid_utf8_path_is_marked_and_hex_encoded() {
        // 0xff is never valid UTF-8. The message must mark the loss and carry the
        // exact lowercase hex of every byte so nothing is silently replaced
        // (invariant 5). The full string is pinned, not a substring.
        let rendered = display_path(b"brok\xffen");
        assert_eq!(rendered, "brok\u{FFFD}en (non-UTF-8; hex: 62726f6bff656e)");
    }
}

#[cfg(test)]
mod projection_tests {
    use super::{SideProjection, project_side};
    use crate::flow::{ImpactBoundary, Impacted, TruthLevel, UnresolvedReason};
    use fd_core::RevisionSide;
    use fd_flow::{
        CallKind, CallSite, Callable, CallableKind, NodeId, NodeKind, ParseStatus,
        RevisionAnalysisResult, RevisionSide as FlowSide,
    };

    fn node_id(
        side: FlowSide,
        path: &[u8],
        kind: NodeKind,
        start: usize,
        end: usize,
        ordinal: u32,
    ) -> NodeId {
        NodeId {
            side,
            path: path.to_vec(),
            kind,
            byte_range: start..end,
            ordinal,
        }
    }

    /// One analyzed side with the rename-source path `a.ts` on the OLD side,
    /// carrying every node role the projection can hold: the changed module
    /// container, two changed callables whose VECTOR order is not NodeId order
    /// (the closure is listed first), a call site in an impact chain, and one
    /// unresolved boundary site.
    fn old_side_result() -> RevisionAnalysisResult {
        RevisionAnalysisResult {
            parse_status: ParseStatus::PartialParse,
            module: Callable {
                id: node_id(FlowSide::Old, b"a.ts", NodeKind::Module, 0, 40, 0),
                kind: CallableKind::Function,
                name: None,
                changed: true,
                partial: true,
            },
            callables: vec![
                Callable {
                    id: node_id(
                        FlowSide::Old,
                        b"a.ts",
                        NodeKind::Callable(CallableKind::Closure),
                        20,
                        36,
                        0,
                    ),
                    kind: CallableKind::Closure,
                    name: Some("z".to_owned()),
                    changed: true,
                    partial: false,
                },
                Callable {
                    id: node_id(
                        FlowSide::Old,
                        b"a.ts",
                        NodeKind::Callable(CallableKind::Function),
                        0,
                        16,
                        0,
                    ),
                    kind: CallableKind::Function,
                    name: Some("f".to_owned()),
                    changed: true,
                    partial: false,
                },
            ],
            callsites: vec![CallSite {
                id: node_id(
                    FlowSide::Old,
                    b"a.ts",
                    NodeKind::Call(CallKind::ThisMethod),
                    10,
                    15,
                    0,
                ),
                kind: CallKind::ThisMethod,
                callee: Some("m".to_owned()),
                changed: true,
                partial: false,
            }],
            imports: Vec::new(),
            exports: Vec::new(),
            explicit_export_names: Vec::new(),
            suppression: None,
        }
    }

    #[test]
    fn a_renamed_old_side_projects_the_rename_source_path_and_node_order() {
        // `b"b.ts"` is the entry's new path, which the projection must ignore:
        // the projected path comes from each node's own id, and for an old
        // side analyzed at a rename source that is `b"a.ts"`.
        let result = old_side_result();
        let changed = vec![
            result.module.id.clone(),
            result.callables[0].id.clone(),
            result.callables[1].id.clone(),
        ];
        let impacted = vec![Impacted {
            callable: result.callables[1].id.clone(),
            via: vec![
                result.callsites[0].id.clone(),
                result.callables[1].id.clone(),
            ],
        }];
        let boundaries = vec![ImpactBoundary {
            site: result.callsites[0].id.clone(),
            level: TruthLevel::Unresolved,
            reason: Some(UnresolvedReason::ReceiverUntyped),
        }];

        let projection: SideProjection =
            project_side(&result, b"b.ts", &changed, &impacted, &boundaries)
                .expect("a projection of its own result cannot fail");

        // The engine analyzes an old side at the rename-source path, so every
        // projected node must carry that path, never the entry's new path.
        assert_eq!(projection.nodes.len(), 4, "{projection:?}");
        for node in &projection.nodes {
            assert_eq!(
                node.path,
                b"a.ts".as_slice(),
                "an old-side node keeps the rename-source path: {node:?}"
            );
            assert_eq!(node.side, RevisionSide::Old, "{node:?}");
        }
        assert_eq!(projection.parse_status, "partialParse");

        // Node order is NodeId order, which the vector order above does NOT
        // provide: module, then the function callable, then the closure
        // callable, then the call site.
        assert_eq!(projection.nodes[0].kind, "module");
        assert!(projection.nodes[0].callable_kind.is_none());
        assert!(projection.nodes[0].partial, "the module is error-recovered");
        assert_eq!(projection.nodes[1].kind, "callable");
        assert_eq!(projection.nodes[1].callable_kind, Some("function"));
        assert_eq!(projection.nodes[1].name.as_deref(), Some("f"));
        assert_eq!(projection.nodes[2].kind, "callable");
        assert_eq!(projection.nodes[2].callable_kind, Some("closure"));
        assert_eq!(projection.nodes[2].name.as_deref(), Some("z"));
        assert_eq!(projection.nodes[3].kind, "call");
        assert_eq!(projection.nodes[3].call_kind, Some("thisMethod"));
        assert_eq!(projection.nodes[3].callee.as_deref(), Some("m"));

        // Every raw id resolves through exactly the slot the projection picked.
        assert_eq!(projection.changed, vec![0, 2, 1]);
        assert_eq!(projection.impacted.len(), 1);
        assert_eq!(projection.impacted[0].callable, 1);
        assert_eq!(projection.impacted[0].via, vec![3, 1]);
        assert_eq!(projection.boundaries.len(), 1);
        assert_eq!(projection.boundaries[0].site, 3);
        assert_eq!(projection.boundaries[0].level, "unresolved");
        assert_eq!(
            projection.boundaries[0].reason,
            Some("receiverUntyped"),
            "the reason label survives"
        );
    }
}
